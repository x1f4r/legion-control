//! macOS and Windows hardware parsers: Apple `ioreg` graphics accelerators, macOS `pmset`
//! battery state, and Windows `SYSTEM_POWER_STATUS` battery parsing.
//!
//! Every parser is a pure function over text or scalar fields compiled on every operating system
//! so unit tests verify all platforms on any host.

use crate::shell::CommandSpec;

use super::{Battery, BatteryState, Gpu, round1};

/// Default macOS graphics query command (`IOAccelerator` registry entries).
pub fn default_macos_gpu_command() -> CommandSpec {
    CommandSpec::argv(
        "/usr/sbin/ioreg",
        ["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"],
    )
}

/// Default macOS battery query command.
pub fn default_macos_battery_command() -> CommandSpec {
    CommandSpec::argv("/usr/bin/pmset", ["-g", "batt"])
}

/// Parse `/usr/sbin/ioreg -r -d 1 -w 0 -c IOAccelerator` output into [`Gpu`] entries.
///
/// Reads only `"model"`, and inside `"PerformanceStatistics"` reads `"Device Utilization %"` and
/// `"In use system memory"` (in bytes), in any order. All other keys are ignored, and empty or
/// malformed output returns an empty list.
pub fn parse_macos_ioreg_gpus(text: &str) -> Vec<Gpu> {
    let mut gpus = Vec::new();
    for block in split_ioreg_blocks(text) {
        if let Some(gpu) = parse_ioreg_block(&block, gpus.len()) {
            gpus.push(gpu);
        }
    }
    gpus
}

fn split_ioreg_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current = String::new();
    let mut saw_header = false;

    for line in text.lines() {
        if line.contains("+-o ") {
            if !current.trim().is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            saw_header = true;
            current.push_str(line);
            current.push('\n');
            continue;
        }
        if !saw_header && line.trim() == "}" {
            current.push_str(line);
            current.push('\n');
            if !current.trim().is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push_str(line);
        current.push('\n');
    }

    if !current.trim().is_empty() {
        blocks.push(current);
    }
    blocks
}

fn parse_ioreg_block(block: &str, idx: usize) -> Option<Gpu> {
    let mut model: Option<String> = None;
    let mut utilization_pct: Option<f64> = None;
    let mut in_use_system_memory: Option<u64> = None;

    for line in block.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_ioreg_key(trimmed, "model") {
            if let Some(parsed) = parse_quoted_string(rest)
                && !parsed.is_empty()
            {
                model = Some(parsed);
            }
        } else if let Some(rest) = strip_ioreg_key(trimmed, "PerformanceStatistics")
            && let Some(dict) = extract_braced_body(rest)
        {
            let (util, mem) = parse_performance_statistics(dict);
            if util.is_some() {
                utilization_pct = util;
            }
            if mem.is_some() {
                in_use_system_memory = mem;
            }
        }
    }

    // Handle multi-line PerformanceStatistics if `-w 0` was omitted or formatted across lines.
    if utilization_pct.is_none()
        && in_use_system_memory.is_none()
        && let Some(pos) = block.find("\"PerformanceStatistics\"")
        && let Some(after) = block[pos + "\"PerformanceStatistics\"".len()..].find('=')
    {
        let rhs = &block[pos + "\"PerformanceStatistics\"".len() + after + 1..];
        if let Some(dict) = extract_braced_body(rhs) {
            let (util, mem) = parse_performance_statistics(dict);
            utilization_pct = util;
            in_use_system_memory = mem;
        }
    }

    if model.is_none() && utilization_pct.is_none() && in_use_system_memory.is_none() {
        return None;
    }

    let name = model.unwrap_or_else(|| "Apple GPU".to_owned());
    let vendor = infer_macos_gpu_vendor(&name);
    // Only mark shared when the vendor is Apple silicon or Intel integrated. Discrete AMD cards
    // on Intel Macs also publish `"In use system memory"` alongside `vramUsedBytes`, so key
    // presence alone does not mean unified/shared memory.
    let memory_shared = matches!(vendor.as_deref(), Some("apple" | "intel"));
    let memory_used = if memory_shared {
        in_use_system_memory
    } else {
        None
    };

    Some(Gpu {
        id: format!("apple:{idx}"),
        name,
        vendor,
        memory_total: None,
        memory_used,
        memory_shared,
        utilization_pct,
        temperature_c: None,
        power_w: None,
        fan_pct: None,
        fan_rpm: None,
    })
}

fn infer_macos_gpu_vendor(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    if lower.contains("apple") {
        Some("apple".to_owned())
    } else if lower.contains("amd") || lower.contains("radeon") {
        Some("amd".to_owned())
    } else if lower.contains("intel") {
        Some("intel".to_owned())
    } else if lower.contains("nvidia") || lower.contains("geforce") {
        Some("nvidia".to_owned())
    } else {
        Some("apple".to_owned())
    }
}

fn strip_ioreg_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix('"')?;
    let rest = rest.strip_prefix(key)?;
    let rest = rest.strip_prefix('"')?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=')?;
    Some(rest.trim_start())
}

fn parse_quoted_string(input: &str) -> Option<String> {
    let rest = input.trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            }
            '"' => return Some(out),
            other => out.push(other),
        }
    }
    None
}

fn extract_braced_body(input: &str) -> Option<&str> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&trimmed[1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_performance_statistics(dict: &str) -> (Option<f64>, Option<u64>) {
    let mut utilization_pct = None;
    let mut in_use_system_memory = None;

    for entry in split_top_level_commas(dict) {
        let trimmed = entry.trim();
        if let Some(val) = strip_ioreg_key(trimmed, "Device Utilization %") {
            if let Ok(num) = val.trim().parse::<f64>()
                && num.is_finite()
                && (0.0..=100.0).contains(&num)
            {
                utilization_pct = Some(round1(num));
            }
        } else if let Some(val) = strip_ioreg_key(trimmed, "In use system memory")
            && let Ok(bytes) = val.trim().parse::<u64>()
        {
            in_use_system_memory = Some(bytes);
        }
    }

    (utilization_pct, in_use_system_memory)
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= input.len() {
        parts.push(&input[start..]);
    }
    parts
}

/// Optional hook for macOS processor temperature readings (owner decision Q1).
///
/// Currently returns `None` so macOS reports `cpu.temperature` under `unreported` with
/// `not_exposed` without calling any private sensor interface.
#[cfg(target_os = "macos")]
pub(super) fn read_macos_cpu_temperature() -> Option<f64> {
    None
}

// ── macOS & Windows battery parsers ──────────────────────────────────────────────────────────

/// Parse macOS `pmset -g batt` output.
///
/// Desktop Macs without an internal battery (or with only an external UPS) print no present
/// `InternalBattery` line and return `None`.
pub fn parse_macos_pmset_batt(text: &str) -> Option<Battery> {
    let mut on_ac: Option<bool> = None;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("'ac power'") {
            on_ac = Some(true);
        } else if lower.contains("'battery power'") {
            on_ac = Some(false);
        }
        if !line.contains("InternalBattery") {
            continue;
        }
        if lower.contains("present: false") {
            continue;
        }
        let after_tab = line.split_once('\t').map_or(line, |(_, rhs)| rhs);
        let parts: Vec<&str> = after_tab.split(';').map(str::trim).collect();
        let percent_token = parts.first()?.split_whitespace().last()?;
        let percent_str = percent_token.strip_suffix('%')?.trim();
        let percent = percent_str.parse::<u8>().ok()?.min(100);

        let state_raw = parts.get(1).copied().unwrap_or("").to_ascii_lowercase();
        let state = if state_raw.contains("discharging") {
            BatteryState::Discharging
        } else if state_raw.contains("not charging") {
            BatteryState::Unknown
        } else if state_raw.contains("charging") || state_raw.contains("finishing charge") {
            BatteryState::Charging
        } else if state_raw.contains("charged") {
            BatteryState::Full
        } else {
            BatteryState::Unknown
        };

        let time_left_s = if matches!(state, BatteryState::Charging | BatteryState::Discharging) {
            parts
                .iter()
                .skip(2)
                .find_map(|segment| parse_pmset_remaining(segment))
        } else {
            None
        };

        return Some(Battery {
            percent,
            state,
            on_ac,
            time_left_s,
        });
    }
    None
}

fn parse_pmset_remaining(segment: &str) -> Option<u64> {
    let token = segment.split_whitespace().next()?;
    let (h, m) = token.split_once(':')?;
    let hours = h.parse::<u64>().ok()?;
    let mins = m.parse::<u64>().ok()?;
    if mins >= 60 {
        return None;
    }
    let secs = hours.saturating_mul(3600).saturating_add(mins * 60);
    (secs > 0).then_some(secs)
}

/// Parse Win32 `SYSTEM_POWER_STATUS` fields into [`Battery`].
///
/// Returns `None` when Windows reports no system battery (`BatteryFlag & 128 != 0`), unknown
/// battery flag (`255`), or unknown charge percentage (`255`).
pub fn parse_windows_power_status(
    ac_line_status: u8,
    battery_flag: u8,
    battery_life_percent: u8,
    battery_life_time: u32,
) -> Option<Battery> {
    if battery_flag == 255 || (battery_flag & 128) != 0 || battery_life_percent > 100 {
        return None;
    }
    let on_ac = match ac_line_status {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let state = if (battery_flag & 8) != 0 {
        BatteryState::Charging
    } else if on_ac == Some(false) {
        BatteryState::Discharging
    } else if on_ac == Some(true) && battery_life_percent >= 99 {
        BatteryState::Full
    } else {
        BatteryState::Unknown
    };
    let time_left_s = if state == BatteryState::Discharging
        && battery_life_time != u32::MAX
        && battery_life_time > 0
    {
        Some(u64::from(battery_life_time))
    } else {
        None
    };
    Some(Battery {
        percent: battery_life_percent,
        state,
        on_ac,
        time_left_s,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn ioreg_parser_reads_apple_silicon_reordered_keys_second_card_and_ignores_garbage() {
        let recorded = r#"
+-o AGXAcceleratorG16X  <class AGXAcceleratorG16X, id 0x100000412, registered, matched, active, busy 0 (1 ms), retain 42>
  {
    "IOClass" = "AGXAcceleratorG16X"
    "model" = "Apple M-series"
    "PerformanceStatistics" = {"Alloc system memory"=2345678901,"Device Utilization %"=26,"In use system memory"=823377920,"Renderer Utilization %"=25,"Tiler Utilization %"=18}
    "IOUserClientClass" = "AGXDeviceUserClient"
  }
"#;
        let gpus = parse_macos_ioreg_gpus(recorded);
        assert_eq!(
            gpus,
            vec![Gpu {
                id: "apple:0".to_owned(),
                name: "Apple M-series".to_owned(),
                vendor: Some("apple".to_owned()),
                memory_total: None,
                memory_used: Some(823_377_920),
                memory_shared: true,
                utilization_pct: Some(26.0),
                temperature_c: None,
                power_w: None,
                fan_pct: None,
                fan_rpm: None,
            }]
        );

        // Keys in another order and a second accelerator (e.g. Intel Mac with discrete AMD card).
        let reordered_two = r#"
+-o IntelAccelerator  <class IntelAccelerator, id 0x100000500, registered, matched, active>
  {
    "PerformanceStatistics" = {"In use system memory"=536870912,"Ignored"={"nested"=1,"a,b"="c"},"Device Utilization %"=14}
    "model" = "Intel Iris Plus"
  }

+-o AMDRadeonX6000  <class AMDRadeonX6000, id 0x100000501, registered, matched, active>
  {
    "PerformanceStatistics" = {"Device Utilization %"=48,"vramUsedBytes"=1073741824}
    "model" = "AMD Radeon Pro 5500M"
  }
"#;
        let pair = parse_macos_ioreg_gpus(reordered_two);
        assert_eq!(pair.len(), 2);
        assert_eq!(pair[0].id, "apple:0");
        assert_eq!(pair[0].name, "Intel Iris Plus");
        assert_eq!(pair[0].vendor.as_deref(), Some("intel"));
        assert_eq!(pair[0].utilization_pct, Some(14.0));
        assert_eq!(pair[0].memory_used, Some(536_870_912));
        assert!(pair[0].memory_shared);

        assert_eq!(pair[1].id, "apple:1");
        assert_eq!(pair[1].name, "AMD Radeon Pro 5500M");
        assert_eq!(pair[1].vendor.as_deref(), Some("amd"));
        assert_eq!(pair[1].utilization_pct, Some(48.0));
        assert_eq!(pair[1].memory_used, None);
        assert!(!pair[1].memory_shared);

        // Discrete AMD card on an Intel Mac publishing `"In use system memory"` alongside
        // `vramUsedBytes` must NOT be marked `memory_shared`.
        let amd_with_sys_mem = r#"
+-o AMDRadeonX6000  <class AMDRadeonX6000, id 0x100000501, registered, matched, active>
  {
    "PerformanceStatistics" = {"In use system memory"=268435456,"Device Utilization %"=48,"vramUsedBytes"=1073741824}
    "model" = "AMD Radeon Pro 5500M"
  }
"#;
        let amd = parse_macos_ioreg_gpus(amd_with_sys_mem);
        assert_eq!(amd.len(), 1);
        assert_eq!(amd[0].vendor.as_deref(), Some("amd"));
        assert_eq!(amd[0].utilization_pct, Some(48.0));
        assert!(!amd[0].memory_shared);
        assert_eq!(amd[0].memory_used, None);

        // Empty and garbage output give no cards.
        assert!(parse_macos_ioreg_gpus("").is_empty());
        assert!(parse_macos_ioreg_gpus("not ioreg output at all\n{broken").is_empty());
        assert!(
            parse_macos_ioreg_gpus(
                "+-o OtherClass <class Other>\n  {\n    \"IOClass\" = \"Other\"\n  }\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn macos_and_windows_battery_parsers_handle_all_states() {
        let charging = "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=4653155)\t84%; charging; 0:42 remaining present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(charging),
            Some(Battery {
                percent: 84,
                state: BatteryState::Charging,
                on_ac: Some(true),
                time_left_s: Some(42 * 60),
            })
        );

        let discharging = "Now drawing from 'Battery Power'\n \
             -InternalBattery-0 (id=4653155)\t78%; discharging; 6:12 remaining present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(discharging),
            Some(Battery {
                percent: 78,
                state: BatteryState::Discharging,
                on_ac: Some(false),
                time_left_s: Some(6 * 3600 + 12 * 60),
            })
        );

        let no_est = "Now drawing from 'Battery Power'\n \
             -InternalBattery-0 (id=4653155)\t65%; discharging; (no estimate) present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(no_est),
            Some(Battery {
                percent: 65,
                state: BatteryState::Discharging,
                on_ac: Some(false),
                time_left_s: None,
            })
        );

        let full = "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=4653155)\t100%; charged; 0:00 remaining present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(full),
            Some(Battery {
                percent: 100,
                state: BatteryState::Full,
                on_ac: Some(true),
                time_left_s: None,
            })
        );

        let finishing = "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=4653155)\t99%; finishing charge; 0:08 remaining present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(finishing),
            Some(Battery {
                percent: 99,
                state: BatteryState::Charging,
                on_ac: Some(true),
                time_left_s: Some(8 * 60),
            })
        );

        let ac_hold = "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=4653155)\t80%; AC attached; not charging present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(ac_hold),
            Some(Battery {
                percent: 80,
                state: BatteryState::Unknown,
                on_ac: Some(true),
                time_left_s: None,
            })
        );

        let spaced = "Now drawing from 'Battery Power'\n \
             -InternalBattery-0 (id=4653155) 52%; discharging; 2:05 remaining present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(spaced),
            Some(Battery {
                percent: 52,
                state: BatteryState::Discharging,
                on_ac: Some(false),
                time_left_s: Some(2 * 3600 + 5 * 60),
            })
        );

        let not_present = "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=4653155)\t0%; not charging; (no estimate) present: false\n";
        assert_eq!(parse_macos_pmset_batt(not_present), None);

        let desktop = "Now drawing from 'AC Power'\n";
        assert_eq!(parse_macos_pmset_batt(desktop), None);

        let ups_only = "Now drawing from 'AC Power'\n \
             -Back-UPS ES 750G (id=123456)\t100%; charged; 0:00 remaining present: true\n";
        assert_eq!(parse_macos_pmset_batt(ups_only), None);

        let bad_time = "Now drawing from 'Battery Power'\n \
             -InternalBattery-0 (id=4653155)\t40%; discharging; 1:75 remaining present: true\n";
        assert_eq!(
            parse_macos_pmset_batt(bad_time),
            Some(Battery {
                percent: 40,
                state: BatteryState::Discharging,
                on_ac: Some(false),
                time_left_s: None,
            })
        );

        assert_eq!(
            parse_windows_power_status(0, 1, 15, 3600),
            Some(Battery {
                percent: 15,
                state: BatteryState::Discharging,
                on_ac: Some(false),
                time_left_s: Some(3600),
            })
        );
        assert_eq!(
            parse_windows_power_status(1, 8, 80, u32::MAX),
            Some(Battery {
                percent: 80,
                state: BatteryState::Charging,
                on_ac: Some(true),
                time_left_s: None,
            })
        );
        assert_eq!(parse_windows_power_status(1, 128, 255, u32::MAX), None);
    }
}
