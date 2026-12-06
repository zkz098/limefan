// SPDX-License-Identifier: GPL-3.0-or-later
//! Intel MSR 与 AMD Ryzen SMU 温度寄存器解码器（纯函数，跨平台可单测）。

/// 解码 Intel `MSR_TEMPERATURE_TARGET` (`0x1A2`) 与 `IA32_THERM_STATUS` (`0x19C`) /
/// `IA32_PACKAGE_THERM_STATUS` (`0x1B1`)。
#[must_use]
pub fn decode_intel_temp(tjmax_msr: u64, therm_status_msr: u64) -> Option<f32> {
    let valid = (therm_status_msr & (1 << 31)) != 0;
    if !valid {
        return None;
    }
    let raw_tjmax = ((tjmax_msr >> 16) & 0xFF) as u32;
    let tjmax = if raw_tjmax == 0 { 100 } else { raw_tjmax };
    let readout = ((therm_status_msr >> 16) & 0x7F) as u32;
    Some(tjmax as f32 - readout as f32)
}

/// 解码 AMD Ryzen `THM_TCON_CUR_TMP` (SMN `0x59800`) 温度寄存器。
#[must_use]
pub fn decode_amd_tctl(raw_cur_tmp: u32, offset_c: f32) -> f32 {
    let step = (raw_cur_tmp >> 21) as f32 * 0.125;
    let range_adjust = if (raw_cur_tmp & (1 << 19)) != 0 { -49.0 } else { 0.0 };
    step + range_adjust + offset_c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_intel_msr_temperature() {
        let tjmax_msr = 100u64 << 16;
        let therm_valid = (1u64 << 31) | (35u64 << 16);
        assert_eq!(decode_intel_temp(tjmax_msr, therm_valid), Some(65.0));

        let therm_invalid = 35u64 << 16;
        assert_eq!(decode_intel_temp(tjmax_msr, therm_invalid), None);
    }

    #[test]
    fn decodes_amd_tctl_with_range_bit() {
        // 60.0 °C = 480 * 0.125
        let raw = 480u32 << 21;
        assert!((decode_amd_tctl(raw, 0.0) - 60.0).abs() < 0.01);

        // range bit (bit 19) subtracts 49.0 °C
        let raw_range = ((480u32 + 392) << 21) | (1 << 19);
        assert!((decode_amd_tctl(raw_range, 0.0) - 60.0).abs() < 0.01);
    }
}
