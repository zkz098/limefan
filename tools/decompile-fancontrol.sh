#!/usr/bin/env bash
# 反编译 Rem0o FanControl（官方发布包中的公开 IL）用于研究与互操作分析。
#
# 用法：  ./tools/decompile-fancontrol.sh [输出目录]    默认 /tmp/fancontrol-src
#
# 依赖：网络、curl、python3、.NET SDK（脚本会用官方脚本装到 ~/.dotnet）
#
# 注意：FanControl 源码闭源。本脚本只反编译其公开发布的二进制，仅用于
#       学习/互操作研究。请勿把反编译产物再分发。

set -euo pipefail

OUT="${1:-/tmp/fancontrol-src}"
WORK="$(mktemp -d)"
export DOTNET_ROOT="${DOTNET_ROOT:-$HOME/.dotnet}"
export PATH="$DOTNET_ROOT:$PATH"
export DOTNET_ROLL_FORWARD=LatestMajor
export DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1

echo "==> 1/4 确保 .NET SDK 可用"
if ! [ -x "$DOTNET_ROOT/dotnet" ]; then
  curl -sSL https://dot.net/v1/dotnet-install.sh -o "$WORK/dotnet-install.sh"
  chmod +x "$WORK/dotnet-install.sh"
  "$WORK/dotnet-install.sh" --channel 9.0 --install-dir "$DOTNET_ROOT"
fi
"$DOTNET_ROOT/dotnet" --version

echo "==> 2/4 安装 ilspycmd（9.1 系列兼容 net9 运行时）"
if ! [ -x "$WORK/tools/ilspycmd" ]; then
  "$DOTNET_ROOT/dotnet" tool install ilspycmd --version 9.1.0.7988 --tool-path "$WORK/tools"
fi
ILSPY="$WORK/tools/ilspycmd"

echo "==> 3/4 下载官方 FanControl.zip（含 FanControl.Plugins.dll 等）"
curl -sL --max-time 300 -o "$WORK/FanControl.zip" \
  https://raw.githubusercontent.com/Rem0o/FanControl.Releases/master/FanControl.zip
mkdir -p "$WORK/x" && (cd "$WORK/x" && python3 -c "import zipfile;zipfile.ZipFile('$WORK/FanControl.zip').extractall('.')")

echo "==> 4/4 反编译到 $OUT"
mkdir -p "$OUT"
for asm in FanControl.Library FanControl.Plugins FanControl.Service; do
  echo "    - $asm.dll"
  "$ILSPY" -p -o "$OUT/$asm" "$WORK/x/$asm.dll" >/dev/null 2>&1 || true
done
"$ILSPY" -p -o "$OUT/FanControl.Exe" "$WORK/x/FanControl.exe" >/dev/null 2>&1 || true

echo
echo "完成。重点文件："
echo "  $OUT/FanControl.Library/FanControl.Domain.Engine/FanControlEngine.cs"
echo "  $OUT/FanControl.Library/FanControl.Domain/Control.cs"
echo "  $OUT/FanControl.Library/FanControl.Domain.FanCurves/*.cs"
echo "  $OUT/FanControl.Library/FanControl.Domain.Utilities/Hysteresis.cs"
echo "  $OUT/FanControl.Library/FanControl.Domain/Calibration.cs"
echo "  $OUT/FanControl.Plugins/FanControl.Plugins/*.cs"
