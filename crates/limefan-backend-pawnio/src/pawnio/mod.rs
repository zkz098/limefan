// SPDX-License-Identifier: GPL-3.0-or-later
//! PawnIO 驱动层：FFI、设备、模块、错误。
//!
//! 这一层**只**负责"把字节送给驱动、把结果拿回来"，不含任何芯片语义。

pub mod device;
pub mod device_ioctl;
pub mod error;
pub mod ffi;
pub mod modules;

pub use device::PawnIoDevice;
pub use device_ioctl::DeviceApi;
pub use error::{PawnIoError, Status};
pub use ffi::{FakePawnIo, LibloadingApi, PawnIoApi, PawnIoHandle};
