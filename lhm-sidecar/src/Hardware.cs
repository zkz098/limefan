// SPDX-License-Identifier: GPL-3.0-or-later
//
// LibreHardwareMonitor 的薄封装。
//
// 这里只有四件事：枚举传感器、读值、写占空比、交还固件。**没有任何判断** ——
// 判断都在 Rust 侧（crates/limefan-backend-lhm），因为那边能在 Linux 上跑测试。

using System.ComponentModel;
using System.Globalization;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Security.Principal;
using LibreHardwareMonitor.Hardware;
using Microsoft.Win32.SafeHandles;
// 命名空间和类同名（LibreHardwareMonitor.PawnIo.PawnIo），必须用别名。
using PawnIoModule = LibreHardwareMonitor.PawnIo.PawnIo;

namespace Limefan.LhmSidecar;

/// <summary>递归刷新全部硬件（LHM 的标准用法）。</summary>
internal sealed class UpdateVisitor : IVisitor
{
    public void VisitComputer(IComputer computer) => computer.Traverse(this);

    public void VisitHardware(IHardware hardware)
    {
        hardware.Update();
        foreach (IHardware sub in hardware.SubHardware)
        {
            sub.Accept(this);
        }
    }

    public void VisitSensor(ISensor sensor)
    {
        // 本程序不消费 LHM 的传感器级回调。
    }

    public void VisitParameter(IParameter parameter)
    {
        // 同上。
    }
}

internal sealed class SidecarOptions
{
    public bool Cpu { get; init; } = true;
    public bool Gpu { get; init; } = true;
    public bool Memory { get; init; } = true;
    public bool Motherboard { get; init; } = true;
    public bool Controller { get; init; } = true;
    public bool Psu { get; init; }
    /// <summary>默认关闭：SMART 探测慢，而且要在部分平台上会唤醒停转的盘。</summary>
    public bool Storage { get; init; }
    public bool Battery { get; init; }
}

/// <summary>LHM 的计算机实例与传感器索引。</summary>
internal sealed class HardwareState : IDisposable
{
    /// <summary>本程序只关心这三类。</summary>
    private static readonly SensorType[] Interesting =
    {
        SensorType.Temperature,
        SensorType.Fan,
        SensorType.Control,
    };

    private readonly Computer _computer;
    private readonly UpdateVisitor _visitor = new();
    private readonly object _gate = new();

    /// <summary>identifier → 传感器。控制点也在里面（<see cref="SensorType.Control"/>）。</summary>
    private readonly Dictionary<string, ISensor> _sensors = new(StringComparer.Ordinal);

    /// <summary>identifier → 可写的 <see cref="IControl"/>（只有它能出现在这里）。</summary>
    private readonly Dictionary<string, IControl> _controls = new(StringComparer.Ordinal);

    /// <summary>上一条真正交给 LHM 的值，用来实现 <c>force</c>。</summary>
    private readonly Dictionary<string, float> _lastWritten = new(StringComparer.Ordinal);

    private int _generation;

    public HardwareState(SidecarOptions options)
    {
        _computer = new Computer
        {
            IsCpuEnabled = options.Cpu,
            IsGpuEnabled = options.Gpu,
            IsMemoryEnabled = options.Memory,
            IsMotherboardEnabled = options.Motherboard,
            IsControllerEnabled = options.Controller,
            IsPsuEnabled = options.Psu,
            IsStorageEnabled = options.Storage,
            IsBatteryEnabled = options.Battery,
        };
        // 我们不消费历史值，关掉它可以省下每个传感器一个环形缓冲。
        _computer.Open();
        lock (_gate)
        {
            // **先更新一次再建索引**，这一步不能省。
            //
            // LHM 的 `IHardware.Sensors` 只返回**已激活**的传感器，而
            // `SuperIOHardware` 的温度/风扇传感器是在 `Update()` 里才
            // `ActivateSensor` 的（构造函数里只激活 Control）。所以在任何
            // Update 之前枚举，第一次 list 会漏掉**全部主板温度和转速** ——
            // 真机上第一次跑就是这个症状：主板只有控制点、配对转速全空。
            RefreshSensors();
            RebuildIndex();
        }

        // 热插拔 GPU / 外接硬盘盒时 LHM 会增删硬件；下一次 list 就能看到新的 id。
        _computer.HardwareAdded += OnHardwareChanged;
        _computer.HardwareRemoved += OnHardwareChanged;
    }

    /// <summary>sidecar 自述，会出现在客户端的 "sidecar：…" 一行里。</summary>
    public string Driver { get; } = BuildDriver();

    private static string BuildDriver()
    {
        string library = $"LibreHardwareMonitorLib {typeof(Computer).Assembly.GetName().Version} / .NET {Environment.Version}";
        string pawnIo = PawnIoModule.IsInstalled ? $"PawnIO {PawnIoModule.Version}" : "PawnIO 未安装";
        string device = ProbePawnIoDevice() is null ? "设备可用" : "设备不可用";
        return $"{library} / {pawnIo} / {device} / {(IsElevated() ? "已提权" : "未提权")}";
    }

    /// <summary>
    /// 开机能看出来"哪里不对"的提示。
    ///
    /// 存在的理由：LHM 的失败是**静默**的。主板那一路被 `Mutexes.WaitIsaBus(100)` 包着，
    /// 拿不到 ISA 总线互斥体就整段跳过 Detect —— 结果就是"温度、风扇一个都没有"，
    /// 而没有任何错误。真机上第一次跑就撞上了这种情况（CPU/GPU 有、主板没有）。
    /// 所以这里把"某个硬件组一个传感器都没有"翻译成一句用户能照做的话。
    /// </summary>
    public List<string> Warnings()
    {
        List<string> warnings = new();

        // PawnIO 的状态必须查三件事，缺一不可：
        //   1. 进程有没有提权（设备访问需要管理员）
        //   2. 注册表里装没装（LHM 自己就是这么判断的）
        //   3. **驱动设备能不能打开** —— 注册表说有、设备打不开是可能的，
        //      而 LHM 在设备打不开时是**静默**的：所有寄存器读返回 0，不报错。
        if (!IsElevated())
        {
            warnings.Add(
                "当前进程**不是**管理员：PawnIO 设备需要提权才能打开，" +
                "所有寄存器读会静默返回 0（主板传感器全空、CPU 温度可能读成 0）。" +
                "请用「以管理员身份运行」的终端启动 sidecar。");
        }
        if (!PawnIoModule.IsInstalled)
        {
            warnings.Add(
                "PawnIO 未安装：主板（Super I/O）与 CPU 的寄存器访问都不可用。" +
                "装好 PawnIO（https://pawnio.eu）之后重启 sidecar。");
        }
        if (ProbePawnIoDevice() is { } deviceProblem)
        {
            warnings.Add(deviceProblem);
        }

        // 主板组：SuperIO 的传感器在 SubHardware 里，所以递归数。
        int boardSensors = 0;
        bool boardPresent = false;
        foreach (IHardware hardware in _computer.Hardware)
        {
            if (hardware.HardwareType == HardwareType.Motherboard)
            {
                boardPresent = true;
                boardSensors += CountInteresting(hardware);
            }
        }
        if (boardSensors == 0)
        {
            warnings.Add(
                (boardPresent
                    ? "发现了主板，但一个温度/风扇/控制传感器都没有。"
                    : "完全没有发现主板。") +
                "常见原因：(1) PawnIO 没装或服务没起来；(2) 有别的程序占着 ISA 总线互斥体" +
                "（HWiNFO、主板厂商的风扇工具、RGB 工具等）—— 关掉它们再试；" +
                "(3) 这块主板的 Super I/O 芯片 LHM 还不支持。" +
                "用 `limefan hardware report` 看 LHM 的原始检测结果（里面会写 Chip ID）。");
        }

        return warnings;
    }

    /// <summary>当前进程是否以管理员运行。</summary>
    private static bool IsElevated()
    {
        try
        {
            using WindowsIdentity identity = WindowsIdentity.GetCurrent();
            return new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator);
        }
        catch (Exception)
        {
            // 查不出来时不要凭空报警告。
            return true;
        }
    }

    /// <summary>
    /// 直接开一次 PawnIO 的设备，把失败原因翻译出来。
    ///
    /// 这一步是必要的，因为 LHM 的 `PawnIo.LoadModuleFromResource` 在设备打不开时
    /// 只是返回一个句柄为 null 的对象，之后每次 `Execute` 都静默返回全 0 ——
    /// 上层完全看不出"驱动其实没在工作"。真机上第一次跑就是这种症状：
    /// CPU 温度传感器在列表里、主板传感器一个都没有。
    /// </summary>
    /// <summary>PawnIO 的设备路径。用常量是因为插值字符串里写反斜杠很容易踩转义。</summary>
    private const string PawnIoDevicePath = @"\\?\GLOBALROOT\Device\PawnIO";

    private static string? ProbePawnIoDevice()
    {
        using SafeFileHandle handle = CreateFileW(
            PawnIoDevicePath,
            0x80000000u | 0x40000000u, // GENERIC_READ | GENERIC_WRITE
            0x00000001u | 0x00000002u, // FILE_SHARE_READ | FILE_SHARE_WRITE
            IntPtr.Zero,
            3u,                        // OPEN_EXISTING
            0x80u,                     // FILE_ATTRIBUTE_NORMAL
            IntPtr.Zero);
        if (!handle.IsInvalid)
        {
            return null;
        }

        int error = Marshal.GetLastWin32Error();
        string reason = error switch
        {
            5 => "拒绝访问 —— sidecar 需要以管理员身份运行",
            2 => "找不到设备 —— PawnIO 驱动没在运行（重装或重启 PawnIO）",
            32 => "设备被独占占用 —— 有别的程序在用 PawnIO",
            _ => $"Win32 错误 {error}（{new Win32Exception(error).Message}）",
        };
        return $"打不开 PawnIO 设备 {PawnIoDevicePath}：{reason}。" +
               "在这种情况下所有寄存器读都会静默返回 0，主板传感器必然是空的。";
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern SafeFileHandle CreateFileW(
        string fileName,
        uint desiredAccess,
        uint shareMode,
        IntPtr securityAttributes,
        uint creationDisposition,
        uint flagsAndAttributes,
        IntPtr templateFile);

    /// <summary>递归数一个硬件子树里我们关心的传感器。</summary>
    private static int CountInteresting(IHardware hardware)
    {
        int count = hardware.Sensors.Count(sensor => Interesting.Contains(sensor.SensorType));
        foreach (IHardware sub in hardware.SubHardware)
        {
            count += CountInteresting(sub);
        }
        return count;
    }

    /// <summary>每个硬件组的传感器数，放进报告里方便一眼看出哪一组是空的。</summary>
    private string GroupSummary()
    {
        System.Text.StringBuilder text = new();
        text.AppendLine("硬件组：");
        foreach (IHardware hardware in _computer.Hardware)
        {
            text.AppendLine(
                string.Create(
                    CultureInfo.InvariantCulture,
                    $"  {hardware.HardwareType,-16} {hardware.Name,-28} 关心的传感器 {CountInteresting(hardware)} 个"));
        }
        return text.ToString();
    }

    /// <summary>刷新全部硬件，把读失败记成警告而不是让整次快照失败。</summary>
    private void RefreshSensors(List<string>? warnings = null)
    {
        try
        {
            _visitor.VisitComputer(_computer);
        }
        catch (Exception error)
        {
            warnings?.Add($"刷新传感器时出错：{error.Message}");
        }
    }

    /// <summary>递归数整个硬件树里我们关心的传感器（用来判断索引是否过期）。</summary>
    private static int CountInterestingIn(IEnumerable<IHardware> hardware)
    {
        int count = 0;
        foreach (IHardware item in hardware)
        {
            count += CountInteresting(item);
        }
        return count;
    }

    private void OnHardwareChanged(IHardware hardware)
    {
        lock (_gate)
        {
            _generation++;
        }
    }

    private void RebuildIndex()
    {
        _sensors.Clear();
        _controls.Clear();
        foreach (IHardware hardware in _computer.Hardware)
        {
            Index(hardware);
        }
    }

    private void Index(IHardware hardware)
    {
        foreach (ISensor sensor in hardware.Sensors)
        {
            if (!Interesting.Contains(sensor.SensorType))
            {
                continue;
            }
            string id = sensor.Identifier.ToString();
            _sensors[id] = sensor;
            // 只有 sensor.Control != null 的才是真正可写的控制点。
            if (sensor.SensorType == SensorType.Control && sensor.Control is { } control)
            {
                _controls[id] = control;
            }
        }
        foreach (IHardware sub in hardware.SubHardware)
        {
            Index(sub);
        }
    }

    public List<SensorDto> List()
    {
        lock (_gate)
        {
            // 上一次 Snapshot 之后可能又有传感器被激活（风扇转起来了、
            // 温度传感器第一次读到值……），所以枚举前重建一次。
            RebuildIndex();
            return _sensors.Values
                .Select(sensor => new SensorDto
                {
                    Id = sensor.Identifier.ToString(),
                    Name = sensor.Name,
                    Hardware = sensor.Hardware.Name ?? "未知硬件",
                    Type = sensor.SensorType.ToString(),
                    Controllable = sensor.Control is not null,
                })
                .OrderBy(dto => dto.Id, StringComparer.Ordinal)
                .ToList();
        }
    }

    /// <summary>快照。三类读数分别回填，读不到的写成 <c>null</c>。</summary>
    public (Dictionary<string, float?> Temps, Dictionary<string, float?> Rpms, Dictionary<string, float?> Duties, List<string> Warnings) Snapshot()
    {
        List<string> warnings = new();
        lock (_gate)
        {
            RefreshSensors(warnings);
            // 这次更新可能又激活了一些传感器（`Sensors` 只包含已激活的），
            // 索引过期就重建 —— 否则它们永远读不到值。
            if (_generation > 0 || CountInterestingIn(_computer.Hardware) != _sensors.Count)
            {
                _generation = 0;
                RebuildIndex();
            }

            Dictionary<string, float?> temps = new(StringComparer.Ordinal);
            Dictionary<string, float?> rpms = new(StringComparer.Ordinal);
            Dictionary<string, float?> duties = new(StringComparer.Ordinal);
            foreach (ISensor sensor in _sensors.Values)
            {
                string id = sensor.Identifier.ToString();
                switch (sensor.SensorType)
                {
                    case SensorType.Temperature:
                        temps[id] = Sanitize(sensor.Value);
                        break;
                    case SensorType.Fan:
                        rpms[id] = Sanitize(sensor.Value);
                        break;
                    case SensorType.Control:
                        duties[id] = Sanitize(_controls.ContainsKey(id) ? sensor.Value : null);
                        break;
                }
            }
            return (temps, rpms, duties, warnings);
        }
    }

    /// <summary>
    /// <c>NaN</c>/<c>±Inf</c> 一律当成"读不到"。System.Text.Json 默认拒绝这些字面量，
    /// 而且对我们来说它们本来也不是有效读数。
    /// </summary>
    private static float? Sanitize(float? value) =>
        value is null || !float.IsFinite(value.Value) ? null : value;

    public void SetPercent(string id, float percent, bool force)
    {
        lock (_gate)
        {
            if (!_controls.TryGetValue(id, out IControl? control))
            {
                if (_sensors.TryGetValue(id, out ISensor? sensor))
                {
                    // 存在但不是可写控制点（例如只读的 Control 读数，或者温度传感器）
                    throw new UnsupportedSensorException(
                        $"{id} 是 {sensor.SensorType} 传感器，不能写");
                }
                throw new UnknownSensorException($"没有这个传感器：{id}");
            }

            // force 的语义：即使这个值与硬件缓存相同，也必须产生一次真实寄存器写。
            // 部分 Super I/O / EC 会忽略"没有变化"的写入，所以先顶一个不同的值。
            if (force && _lastWritten.TryGetValue(id, out float previous) && Math.Abs(previous - percent) < 0.5f)
            {
                control.SetSoftware(percent >= 99f ? 98f : percent + 1f);
            }
            control.SetSoftware(percent);
            _lastWritten[id] = percent;
        }
    }

    /// <summary>交还固件缺省（BIOS 曲线 / 显卡的 zero-RPM 自动模式）。</summary>
    public void RestoreDefault(string id)
    {
        lock (_gate)
        {
            if (!_controls.TryGetValue(id, out IControl? control))
            {
                if (_sensors.TryGetValue(id, out ISensor? sensor))
                {
                    throw new UnsupportedSensorException(
                        $"{id} 是 {sensor.SensorType} 传感器，不能交还");
                }
                throw new UnknownSensorException($"没有这个传感器：{id}");
            }
            control.SetDefault();
            _lastWritten.Remove(id);
        }
    }

    public string Report()
    {
        lock (_gate)
        {
            try
            {
                return GroupSummary() + Environment.NewLine + _computer.GetReport();
            }
            catch (Exception error)
            {
                return $"生成报告失败：{error.Message}";
            }
        }
    }

    public int SensorCount
    {
        get
        {
            lock (_gate)
            {
                return _sensors.Count;
            }
        }
    }

    public void Dispose()
    {
        _computer.HardwareAdded -= OnHardwareChanged;
        _computer.HardwareRemoved -= OnHardwareChanged;
        try
        {
            _computer.Close();
        }
        catch (Exception)
        {
            // 关闭路径上的异常没有意义：进程本来就要退了。
        }
    }
}

internal sealed class UnknownSensorException(string message) : Exception(message);

internal sealed class UnsupportedSensorException(string message) : Exception(message);

internal static class Program
{
    /// <summary>
    /// 允许同时存在的管道实例数。
    ///
    /// 必须大于 1：客户端可能"没关连接就消失"（例如调用超时之后重连 —— 它那边的
    /// 读线程还阻塞在 read 上，句柄没关），那条僵尸连接会一直占着它自己那一个实例。
    /// 只有 1 个实例时，新连接直接连不上，表现就是"客户端重启之后再也连不上"。
    /// </summary>
    private const int MaxConnections = 4;

    private static int Main(string[] args)
    {
        string? pipeName = null;
        bool storage = false;
        bool help = false;

        for (int i = 0; i < args.Length; i++)
        {
            switch (args[i])
            {
                case "--pipe":
                    pipeName = i + 1 < args.Length ? args[++i] : null;
                    if (string.IsNullOrWhiteSpace(pipeName))
                    {
                        Console.Error.WriteLine("--pipe 需要一个名字");
                        return 1;
                    }
                    break;
                case "--storage":
                    storage = true;
                    break;
                case "--help":
                case "-h":
                    help = true;
                    break;
                default:
                    Console.Error.WriteLine($"无法识别的参数：{args[i]}");
                    return 1;
            }
        }

        if (help)
        {
            Console.WriteLine(
                """
                lhm-sidecar —— 把 LibreHardwareMonitor 通过命名管道暴露给 limefan。

                用法：lhm-sidecar [--pipe NAME] [--storage]

                  --pipe NAME   管道名（默认 limefan-lhm，即 \\.\pipe\limefan-lhm）
                  --storage     同时枚举硬盘（SMART 探测较慢，默认关闭）
                  --help        显示这份说明

                说明：需要管理员权限才能加载 LHM 的底层驱动并写风扇寄存器。
                """);
            return 0;
        }

        pipeName ??= Protocol.DefaultPipe;
        return Run(pipeName, new SidecarOptions { Storage = storage });
    }

    private static int Run(string pipeName, SidecarOptions options)
    {
        // 同一个管道名只允许一个 sidecar：否则两个进程会抢着写同一批寄存器。
        using Mutex mutex = new(initiallyOwned: true, $"Global\\limefan-lhm-{pipeName}", out bool isFirst);
        if (!isFirst)
        {
            Console.Error.WriteLine($"已经有一个 sidecar 在使用管道 `{pipeName}`");
            return 1;
        }

        using HardwareState hardware = new(options);
        Console.Error.WriteLine($"lhm-sidecar 就绪：管道 {pipeName}，{hardware.SensorCount} 个传感器");
        Console.Error.WriteLine($"驱动：{hardware.Driver}");

        while (true)
        {
            // 每条连接都要一个新的 NamedPipeServerStream：一个实例只能服务一次连接。
            NamedPipeServerStream server;
            try
            {
                server = new NamedPipeServerStream(
                    pipeName,
                    PipeDirection.InOut,
                    MaxConnections,
                    PipeTransmissionMode.Byte,
                    PipeOptions.Asynchronous);
                server.WaitForConnection();
            }
            catch (Exception error)
            {
                // 客户端在握手途中断开，或者管道被另一个进程抢走：继续等下一次连接。
                Console.Error.WriteLine($"等待连接失败：{error.Message}");
                continue;
            }

            // 每条连接交给独立任务：accept 循环立刻回去等下一位。
            // 这样一条"客户端没关就消失"的僵尸连接不会挡住新连接。
            NamedPipeServerStream connection = server;
            _ = Task.Run(() =>
            {
                try
                {
                    if (!Serve(connection, hardware))
                    {
                        // 收到 shutdown。主循环此时正阻塞在 WaitForConnection 上，
                        // 叫不醒它，所以这里把控制权交还固件之后直接退出。
                        RestoreAll(hardware);
                        Console.Error.WriteLine("收到 shutdown，退出");
                        Environment.Exit(0);
                    }
                }
                catch (Exception error)
                {
                    Console.Error.WriteLine($"连接结束：{error.Message}");
                }
                finally
                {
                    connection.Dispose();
                }
            });
        }
    }

    private static void RestoreAll(HardwareState hardware)
    {
        foreach (SensorDto sensor in hardware.List())
        {
            if (!sensor.Controllable)
            {
                continue;
            }
            try
            {
                hardware.RestoreDefault(sensor.Id);
            }
            catch (Exception error)
            {
                Console.Error.WriteLine($"交还 {sensor.Id} 失败：{error.Message}");
            }
        }
    }

    /// <summary>处理一条连接。返回 <c>false</c> 表示收到 shutdown。</summary>
    private static bool Serve(Stream stream, HardwareState hardware)
    {
        while (true)
        {
            byte[]? frame;
            try
            {
                frame = Framing.ReadFrame(stream);
            }
            catch (Exception error)
            {
                Console.Error.WriteLine($"读取失败，断开这条连接：{error.Message}");
                return true;
            }
            if (frame is null)
            {
                return true; // 客户端断开
            }

            Request? request;
            try
            {
                request = System.Text.Json.JsonSerializer.Deserialize<Request>(frame, Protocol.Json);
            }
            catch (Exception error)
            {
                Framing.WriteResponse(stream, Response.Failure(ErrorKinds.InvalidRequest, $"报文无法解析：{error.Message}"));
                continue;
            }
            if (request?.Op is null)
            {
                Framing.WriteResponse(stream, Response.Failure(ErrorKinds.InvalidRequest, "报文缺少 op"));
                continue;
            }

            (Response response, bool shutdown) = Dispatch(request, hardware);
            try
            {
                Framing.WriteResponse(stream, response);
            }
            catch (Exception error)
            {
                Console.Error.WriteLine($"回写失败，断开这条连接：{error.Message}");
                return true;
            }
            if (shutdown)
            {
                return false;
            }
        }
    }

    private static (Response, bool) Dispatch(Request request, HardwareState hardware)
    {
        try
        {
            switch (request.Op)
            {
                case "hello":
                    return (new Response
                    {
                        Ok = true,
                        Protocol = Protocol.Version,
                        Driver = hardware.Driver,
                        Warnings = hardware.Warnings(),
                    }, false);

                case "list":
                    return (new Response { Ok = true, Sensors = hardware.List() }, false);

                case "snapshot":
                {
                    (Dictionary<string, float?> temps,
                        Dictionary<string, float?> rpms,
                        Dictionary<string, float?> duties,
                        List<string> warnings) = hardware.Snapshot();
                    return (new Response
                    {
                        Ok = true,
                        Temps = temps,
                        Rpms = rpms,
                        Duties = duties,
                        Warnings = warnings.Count > 0 ? warnings : null,
                    }, false);
                }

                case "set":
                {
                    if (request.Id is null || request.Percent is null)
                    {
                        return (Response.Failure(ErrorKinds.InvalidRequest, "set 需要 id 与 percent"), false);
                    }
                    float percent = request.Percent.Value;
                    if (!float.IsFinite(percent) || percent < 0f || percent > 100f)
                    {
                        return (Response.Failure(
                            ErrorKinds.InvalidRequest,
                            string.Create(CultureInfo.InvariantCulture, $"percent 必须落在 0..=100，收到 {percent}")), false);
                    }
                    hardware.SetPercent(request.Id, percent, request.Force ?? false);
                    return (Response.Succeed(), false);
                }

                case "restore":
                {
                    if (request.Id is null)
                    {
                        return (Response.Failure(ErrorKinds.InvalidRequest, "restore 需要 id"), false);
                    }
                    hardware.RestoreDefault(request.Id);
                    return (Response.Succeed(), false);
                }

                case "report":
                    return (new Response { Ok = true, Report = hardware.Report() }, false);

                case "shutdown":
                    return (Response.Succeed(), true);

                default:
                    return (Response.Failure(ErrorKinds.InvalidRequest, $"未知操作：{request.Op}"), false);
            }
        }
        catch (UnknownSensorException error)
        {
            return (Response.Failure(ErrorKinds.UnknownSensor, error.Message), false);
        }
        catch (UnsupportedSensorException error)
        {
            return (Response.Failure(ErrorKinds.Unsupported, error.Message), false);
        }
        catch (Exception error)
        {
            // 驱动层的异常（LHM 内部、WinRing0/PawnIO 加载失败……）都归到 driver。
            return (Response.Failure(ErrorKinds.Driver, error.Message), false);
        }
    }
}
