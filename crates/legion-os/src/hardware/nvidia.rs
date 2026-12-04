//! `nvidia-smi` command builders and pure output parsers for GPU summary and per-process memory.

use std::collections::HashMap;

use crate::shell::CommandSpec;

use super::{Gpu, MIB, round1};

/// Default `nvidia-smi` invocation for GPU summary readings, including card index and fan speed
/// percentage.
pub fn default_nvidia_gpu_command() -> CommandSpec {
    CommandSpec::argv(
        "nvidia-smi",
        [
            "--query-gpu=index,name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw,fan.speed",
            "--format=csv,noheader,nounits",
        ],
    )
}

/// Default `nvidia-smi` invocation for compute process GPU memory.
pub fn default_nvidia_compute_procs_command() -> CommandSpec {
    CommandSpec::argv(
        "nvidia-smi",
        [
            "--query-compute-apps=pid,used_gpu_memory",
            "--format=csv,noheader,nounits",
        ],
    )
}

/// Default `nvidia-smi` invocation for combined compute and graphics process GPU memory.
pub fn default_nvidia_pmon_procs_command() -> CommandSpec {
    CommandSpec::argv("nvidia-smi", ["pmon", "-c", "1", "-s", "m"])
}

/// Parse `nvidia-smi --query-gpu=[index,]name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw[,fan.speed] --format=csv,noheader,nounits`.
///
/// Accepts 8 columns (`index` + `fan.speed`, the default query), 7 columns (either `index` without
/// `fan.speed` or legacy output with `fan.speed` and no `index`), and 6 columns (legacy output
/// without `index` or `fan.speed`). Uses the reported card `index` for `id` (`nvidia:<index>`)
/// when present so a malformed line never shifts later cards' ids. Drops any line whose numeric
/// columns are neither valid numbers nor recognized `nvidia-smi` N/A sentinels (`[N/A]`,
/// `[Not Supported]`, `N/A`, `-`).
pub fn parse_nvidia_gpus(text: &str) -> Vec<Gpu> {
    let mut out = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        let (card_idx, col_offset, has_fan) = match fields.len() {
            8 => {
                let Ok(idx) = fields[0].parse::<u32>() else {
                    continue;
                };
                (idx as usize, 1usize, true)
            }
            7 => {
                if let Ok(idx) = fields[0].parse::<u32>()
                    && parse_nvidia_opt_u64(fields[1]).is_err()
                {
                    (idx as usize, 1usize, false)
                } else {
                    (out.len(), 0usize, true)
                }
            }
            6 => (out.len(), 0usize, false),
            _ => continue,
        };
        let name = fields[col_offset];
        if name.is_empty() {
            continue;
        }
        let Ok(memory_total) = parse_nvidia_opt_u64(fields[col_offset + 1]) else {
            continue;
        };
        let Ok(memory_used) = parse_nvidia_opt_u64(fields[col_offset + 2]) else {
            continue;
        };
        let Ok(utilization_pct) = parse_nvidia_opt_f64(fields[col_offset + 3]) else {
            continue;
        };
        let Ok(temperature_c) = parse_nvidia_opt_f64(fields[col_offset + 4]) else {
            continue;
        };
        let Ok(power_w) = parse_nvidia_opt_f64(fields[col_offset + 5]) else {
            continue;
        };
        let fan_pct = if has_fan {
            let Ok(fan) = parse_nvidia_opt_f64(fields[col_offset + 6]) else {
                continue;
            };
            fan.filter(|f| (0.0..=100.0).contains(f)).map(round1)
        } else {
            None
        };

        out.push(Gpu {
            id: format!("nvidia:{card_idx}"),
            name: name.to_owned(),
            vendor: Some("nvidia".to_owned()),
            memory_total: memory_total.map(|mib| mib.saturating_mul(MIB)),
            memory_used: memory_used.map(|mib| mib.saturating_mul(MIB)),
            memory_shared: false,
            utilization_pct: utilization_pct
                .filter(|u| (0.0..=100.0).contains(u))
                .map(round1),
            temperature_c: temperature_c
                .filter(|t| (-40.0..150.0).contains(t))
                .map(round1),
            power_w: power_w.filter(|w| (0.0..2000.0).contains(w)).map(round1),
            fan_pct,
            fan_rpm: None,
        });
    }
    out
}

/// Parse `nvidia-smi --query-compute-apps=pid,used_gpu_memory --format=csv,noheader,nounits`,
/// summing bytes per PID across GPUs.
pub fn parse_nvidia_compute_procs(text: &str) -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        if fields.len() != 2 {
            continue;
        }
        let Ok(pid) = fields[0].parse::<u32>() else {
            continue;
        };
        let Ok(Some(mib)) = parse_nvidia_opt_u64(fields[1]) else {
            continue;
        };
        if mib == 0 {
            continue;
        }
        let bytes = mib.saturating_mul(MIB);
        out.entry(pid)
            .and_modify(|sum: &mut u64| *sum = sum.saturating_add(bytes))
            .or_insert(bytes);
    }
    out
}

/// Parse `nvidia-smi pmon -c 1 -s m`, summing framebuffer memory (in bytes) per PID across GPUs.
pub fn parse_nvidia_pmon_procs(text: &str) -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        // Columns: gpu, pid, type (C/G/C+G), fb (MB), [ccpm (MB)], command
        if cols.len() < 5 {
            continue;
        }
        if cols[0].parse::<u32>().is_err() {
            continue;
        }
        let Ok(pid) = cols[1].parse::<u32>() else {
            continue;
        };
        if !matches!(cols[2], "C" | "G" | "C+G") {
            continue;
        }
        let Ok(Some(mib)) = parse_nvidia_opt_u64(cols[3]) else {
            continue;
        };
        if mib == 0 {
            continue;
        }
        let bytes = mib.saturating_mul(MIB);
        out.entry(pid)
            .and_modify(|sum: &mut u64| *sum = sum.saturating_add(bytes))
            .or_insert(bytes);
    }
    out
}

fn is_nvidia_na_sentinel(trimmed: &str) -> bool {
    trimmed == "-"
        || trimmed.eq_ignore_ascii_case("N/A")
        || trimmed.eq_ignore_ascii_case("[N/A]")
        || trimmed.eq_ignore_ascii_case("[Not Supported]")
}

fn parse_nvidia_opt_u64(raw: &str) -> Result<Option<u64>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(());
    }
    if is_nvidia_na_sentinel(trimmed) {
        return Ok(None);
    }
    if let Ok(val) = trimmed.parse::<u64>() {
        return Ok(Some(val));
    }
    if let Ok(val) = trimmed.parse::<f64>()
        && val.is_finite()
        && val >= 0.0
    {
        return Ok(Some(val.round() as u64));
    }
    Err(())
}

fn parse_nvidia_opt_f64(raw: &str) -> Result<Option<f64>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(());
    }
    if is_nvidia_na_sentinel(trimmed) {
        return Ok(None);
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(Some)
        .ok_or(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::hardware::merge_gpu_process_memory;

    #[test]
    fn nvidia_gpu_parser_handles_index_fan_speed_na_legacy_columns_and_malformed_lines() {
        // Current 8-column query with explicit card index: malformed card 0 must not shift card 1.
        let indexed = parse_nvidia_gpus(
            "0, NVIDIA GeForce RTX 4070, badmem, 1024, 7, 42, 31.25, 35\n\
             1, NVIDIA GeForce RTX 4070, 12282, 1024, 7, 42, 31.25, 35\n\
             2, NVIDIA A2, [N/A], 0, [N/A], [Not Supported], [N/A], [N/A]\n",
        );
        assert_eq!(indexed.len(), 2);
        assert_eq!(indexed[0].id, "nvidia:1");
        assert_eq!(indexed[0].temperature_c, Some(42.0));
        assert_eq!(indexed[0].power_w, Some(31.3));
        assert_eq!(indexed[0].fan_pct, Some(35.0));
        assert_eq!(indexed[0].fan_rpm, None);

        assert_eq!(indexed[1].id, "nvidia:2");
        assert_eq!(indexed[1].memory_total, None);
        assert_eq!(indexed[1].temperature_c, None);
        assert_eq!(indexed[1].power_w, None);
        assert_eq!(indexed[1].fan_pct, None);

        // Legacy 7-column output (no index, with fan.speed) and 6-column output (no fan.speed).
        let legacy7 = parse_nvidia_gpus("NVIDIA GeForce RTX 4070, 12282, 1024, 7, 42, 31.25, 35\n");
        assert_eq!(legacy7.len(), 1);
        assert_eq!(legacy7[0].id, "nvidia:0");
        assert_eq!(legacy7[0].fan_pct, Some(35.0));

        let legacy6 = parse_nvidia_gpus("NVIDIA GeForce RTX 4070, 12282, 9120, 69, 68, 245.50\n");
        assert_eq!(legacy6.len(), 1);
        assert_eq!(legacy6[0].id, "nvidia:0");
        assert_eq!(legacy6[0].fan_pct, None);
        assert_eq!(legacy6[0].power_w, Some(245.5));

        // Malformed lines, wrong column counts, bad index, and non-numeric fan speeds are dropped.
        let bad = parse_nvidia_gpus(
            "NVIDIA GeForce RTX 4070, 12282, 1024, 7\n\
             Failed to initialize NVML, driver error, please check, logs, code, 99\n\
             badidx, NVIDIA GeForce RTX 4070, 12282, 1024, 7, 42, 31.25, 40\n\
             0, NVIDIA GeForce RTX 4070, 12282, 1024, 7, 42, 31.25, 40, extra\n\
             0, NVIDIA GeForce RTX 4070, 12282, 1024, 7, 42, 31.25, badfan\n\
             garbage\n",
        );
        assert!(bad.is_empty());
    }

    #[test]
    fn nvidia_process_memory_parsers_merge_compute_and_pmon() {
        let compute =
            parse_nvidia_compute_procs("100, 4096\n100, 1024\n200, [N/A]\n300, 512, extra\nbad\n");
        let pmon = parse_nvidia_pmon_procs(
            "# gpu         pid   type     fb   ccpm    command\n\
             # Idx           #    C/G     MB     MB    name\n\
                 0         100    C+G   4000      -    python3\n\
                 0         300      G    512      -    firefox\n\
                 0         400    BAD    256      -    bogus\n\
                 0           -      -      -      -    -\n",
        );
        let merged = merge_gpu_process_memory(compute, pmon);
        assert_eq!(merged.get(&100), Some(&(5120 * MIB)));
        assert_eq!(merged.get(&200), None);
        assert_eq!(merged.get(&300), Some(&(512 * MIB)));
        assert_eq!(merged.get(&400), None);
    }
}
