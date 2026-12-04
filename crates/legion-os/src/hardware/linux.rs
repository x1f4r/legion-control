//! Linux sysfs hardware probes: hwmon CPU temperature, other temperatures and fans,
//! power_supply battery, and DRM graphics cards.
//!
//! Every reader accepts `sys_root: &Path` and validates that every opened path canonicalizes
//! inside `sys_root` and is a regular file (never a FIFO, socket, or device node), so tests run
//! deterministically against fixture trees on every operating system.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::{
    Battery, BatteryState, FanSensor, Gpu, MAX_SENSOR_FANS, MAX_SENSOR_TEMPERATURES,
    PROBE_CAPTURE_LIMIT, SensorKind, Sensors, TemperatureSensor, round1,
};

/// Canonicalized sysfs root guaranteeing every read resolves inside the tree and only opens
/// regular files (never FIFOs, sockets, or device nodes).
pub(super) struct SysfsTree {
    canon_root: PathBuf,
}

impl SysfsTree {
    pub(super) fn open(sys_root: &Path) -> Option<Self> {
        let canon_root = fs::canonicalize(sys_root).ok()?;
        Some(Self { canon_root })
    }

    pub(super) fn read_trimmed(&self, path: &Path) -> Option<String> {
        let resolved = fs::canonicalize(path).ok()?;
        if !resolved.starts_with(&self.canon_root) {
            return None;
        }
        let meta = fs::symlink_metadata(&resolved).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NONBLOCK);
        }
        let file = opts.open(&resolved).ok()?;
        if !file.metadata().ok()?.file_type().is_file() {
            return None;
        }
        let mut buf = Vec::new();
        file.take(PROBE_CAPTURE_LIMIT as u64)
            .read_to_end(&mut buf)
            .ok()?;
        let text = String::from_utf8(buf).ok()?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    pub(super) fn read_u64(&self, path: &Path) -> Option<u64> {
        self.read_trimmed(path)?.parse::<u64>().ok()
    }
}

// ── Linux sysfs: hwmon (CPU temperature) ─────────────────────────────────────────────────────

/// Read the processor package temperature from a Linux sysfs root (`<sys_root>/class/hwmon` with
/// fallback to `<sys_root>/class/thermal`).
pub fn read_linux_cpu_temperature(sys_root: &Path) -> Option<f64> {
    let tree = SysfsTree::open(sys_root)?;
    if let Some((_, temp)) = read_hwmon_cpu_temperature(&tree, &sys_root.join("class/hwmon")) {
        return Some(temp);
    }
    read_thermal_zone_cpu_temperature(&tree, &sys_root.join("class/thermal"))
}

/// Returns `(chosen_hwmon_canonical_path, temperature_c)` when a CPU hwmon sensor is found.
fn read_hwmon_cpu_temperature(tree: &SysfsTree, hwmon_dir: &Path) -> Option<(PathBuf, f64)> {
    let entries = sorted_dir_entries(hwmon_dir)?;
    let mut best: Option<(u8, f64, PathBuf)> = None;

    for path in entries {
        let Some(driver) = tree.read_trimmed(&path.join("name")) else {
            continue;
        };
        let driver_lower = driver.to_ascii_lowercase();
        let Some(priority) = cpu_hwmon_priority(&driver_lower) else {
            continue;
        };

        let readings = read_hwmon_temps(tree, &path);
        let Some(temp) = select_cpu_hwmon_temp(&driver_lower, &readings) else {
            continue;
        };

        let replace = match &best {
            None => true,
            Some((best_prio, best_temp, _)) => {
                priority < *best_prio || (priority == *best_prio && temp > *best_temp)
            }
        };
        if replace {
            let canon = fs::canonicalize(&path).unwrap_or(path);
            best = Some((priority, temp, canon));
        }
    }

    best.map(|(_, temp, path)| (path, round1(temp)))
}

/// Lower number = stronger match for a CPU package sensor.
fn cpu_hwmon_priority(driver: &str) -> Option<u8> {
    match driver {
        "coretemp" | "k10temp" | "zenpower" | "fam15h_power" => Some(0),
        "cpu_thermal" | "soc_thermal" | "bcm2835_thermal" | "scpi_sensors" => Some(1),
        "x86_pkg_temp" => Some(2),
        "acpitz" => Some(3),
        _ => None,
    }
}

/// Drivers that exclusively measure the processor package/die and must never be repeated in
/// `sensors.temperatures`.
fn is_dedicated_cpu_hwmon(driver_lower: &str) -> bool {
    matches!(
        driver_lower,
        "coretemp"
            | "k10temp"
            | "zenpower"
            | "fam15h_power"
            | "cpu_thermal"
            | "soc_thermal"
            | "bcm2835_thermal"
            | "scpi_sensors"
            | "x86_pkg_temp"
    )
}

/// Drivers that belong to a graphics card and must not be repeated in `sensors.temperatures` or
/// `sensors.fans`.
fn is_gpu_hwmon_driver(driver_lower: &str) -> bool {
    matches!(
        driver_lower,
        "amdgpu" | "radeon" | "nouveau" | "i915" | "xe" | "panfrost" | "etnaviv" | "v3d" | "vc4"
    )
}

fn select_cpu_hwmon_temp(driver: &str, readings: &[(Option<String>, f64)]) -> Option<f64> {
    if readings.is_empty() {
        return None;
    }
    // Prefer an explicit package/die label when present.
    let preferred_labels: &[&str] = match driver {
        "coretemp" => &["package id", "package"],
        "k10temp" | "zenpower" => &["tctl", "tdie", "tccd1"],
        _ => &["package", "cpu", "tctl", "tdie"],
    };
    for needle in preferred_labels {
        let mut matched: Option<f64> = None;
        for (label, temp) in readings {
            if let Some(lbl) = label
                && lbl.to_ascii_lowercase().contains(needle)
            {
                matched = Some(matched.map_or(*temp, |prev| prev.max(*temp)));
            }
        }
        if matched.is_some() {
            return matched;
        }
    }
    // Fall back to the highest valid reading on that CPU hwmon device.
    readings.iter().map(|(_, t)| *t).reduce(f64::max)
}

fn read_hwmon_temps(tree: &SysfsTree, dir: &Path) -> Vec<(Option<String>, f64)> {
    let Some(entries) = sorted_dir_entries(dir) else {
        return Vec::new();
    };
    let mut indexed: Vec<(u32, PathBuf, String)> = Vec::new();
    for entry in entries {
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("temp") else {
            continue;
        };
        let Some(index_str) = rest.strip_suffix("_input") else {
            continue;
        };
        if index_str.is_empty() || !index_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(num) = index_str.parse::<u32>() else {
            continue;
        };
        let owned = index_str.to_owned();
        indexed.push((num, entry, owned));
    }
    indexed.sort_by_key(|(num, _, _)| *num);

    let mut out = Vec::new();
    for (_, entry, index_str) in indexed {
        let Some(raw) = tree.read_trimmed(&entry) else {
            continue;
        };
        let Some(temp_c) = parse_millidegrees(&raw) else {
            continue;
        };
        let label = tree.read_trimmed(&dir.join(format!("temp{index_str}_label")));
        out.push((label, temp_c));
    }
    out
}

fn read_hwmon_fans(tree: &SysfsTree, dir: &Path) -> Vec<(Option<String>, u32)> {
    let Some(entries) = sorted_dir_entries(dir) else {
        return Vec::new();
    };
    let mut indexed: Vec<(u32, PathBuf, String)> = Vec::new();
    for entry in entries {
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("fan") else {
            continue;
        };
        let Some(index_str) = rest.strip_suffix("_input") else {
            continue;
        };
        if index_str.is_empty() || !index_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(num) = index_str.parse::<u32>() else {
            continue;
        };
        let owned = index_str.to_owned();
        indexed.push((num, entry, owned));
    }
    indexed.sort_by_key(|(num, _, _)| *num);

    let mut out = Vec::new();
    for (_, entry, index_str) in indexed {
        let Some(raw) = tree.read_trimmed(&entry) else {
            continue;
        };
        let Ok(rpm) = raw.parse::<u32>() else {
            continue;
        };
        let label = tree.read_trimmed(&dir.join(format!("fan{index_str}_label")));
        out.push((label, rpm));
    }
    out
}

fn read_thermal_zone_cpu_temperature(tree: &SysfsTree, thermal_dir: &Path) -> Option<f64> {
    let entries = sorted_dir_entries(thermal_dir)?;
    let mut best: Option<(u8, f64)> = None;
    for path in entries {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("thermal_zone") {
            continue;
        }
        let Some(kind) = tree.read_trimmed(&path.join("type")) else {
            continue;
        };
        let lower = kind.to_ascii_lowercase();
        let priority = match lower.as_str() {
            "x86_pkg_temp" | "cpu-thermal" | "cpu_thermal" | "soc-thermal" | "soc_thermal" => 0,
            "acpitz" => 1,
            _ => continue,
        };
        let Some(raw) = tree.read_trimmed(&path.join("temp")) else {
            continue;
        };
        let Some(temp_c) = parse_millidegrees(&raw) else {
            continue;
        };
        let replace = match best {
            None => true,
            Some((best_prio, best_temp)) => {
                priority < best_prio || (priority == best_prio && temp_c > best_temp)
            }
        };
        if replace {
            best = Some((priority, temp_c));
        }
    }
    best.map(|(_, t)| round1(t))
}

fn parse_millidegrees(raw: &str) -> Option<f64> {
    let milli = raw.trim().parse::<i64>().ok()?;
    let celsius = (milli as f64) / 1000.0;
    if celsius.is_finite() && (-40.0..150.0).contains(&celsius) {
        Some(celsius)
    } else {
        None
    }
}

// ── Linux sysfs: hwmon (other temperatures and fans) ─────────────────────────────────────────

/// Classify a non-CPU, non-GPU Linux hwmon chip name into `"disk"`, `"board"`, or `"other"`.
pub fn classify_hwmon_sensor_kind(chip: &str) -> SensorKind {
    let lower = chip.trim().to_ascii_lowercase();
    if lower == "nvme" || lower.starts_with("nvme") || lower == "drivetemp" {
        return SensorKind::Disk;
    }
    if lower == "acpitz"
        || lower == "acpi"
        || lower.starts_with("nct6")
        || lower.starts_with("it87")
        || lower.starts_with("f718")
        || lower.starts_with("w836")
        || lower.starts_with("w837")
        || lower.starts_with("lm7")
        || lower.starts_with("lm8")
        || lower.starts_with("lm9")
        || lower.starts_with("asus_ec")
        || lower.starts_with("asus-ec")
        || lower.starts_with("gigabyte_wmi")
        || lower.starts_with("dell_smm")
        || lower.starts_with("thinkpad")
        || lower.starts_with("pch_")
        || lower == "spd5118"
        || lower == "jc42"
    {
        return SensorKind::Board;
    }
    SensorKind::Other
}

/// Collect canonical paths of every hwmon directory owned by a DRM graphics card under
/// `<sys_root>/class/drm/card*/device/hwmon/*`.
fn collect_drm_hwmon_paths(sys_root: &Path) -> HashSet<PathBuf> {
    let mut paths = HashSet::new();
    let Some(cards) = sorted_dir_entries(&sys_root.join("class/drm")) else {
        return paths;
    };
    for card_path in cards {
        let Some(name) = card_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(num) = name.strip_prefix("card") else {
            continue;
        };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Some(hwmons) = sorted_dir_entries(&card_path.join("device/hwmon")) else {
            continue;
        };
        for hwmon in hwmons {
            if let Ok(canon) = fs::canonicalize(&hwmon) {
                paths.insert(canon);
            }
        }
    }
    paths
}

/// Read non-CPU, non-GPU temperatures and non-GPU fans from `<sys_root>/class/hwmon`.
///
/// Processor package sensors and listed DRM graphics card sensors are excluded so they are not
/// repeated alongside `cpu.temperature_c` and `gpus[]`. At most 16 temperature entries and 8 fan
/// entries are returned.
pub fn read_linux_sensors(sys_root: &Path) -> Sensors {
    let Some(tree) = SysfsTree::open(sys_root) else {
        return Sensors::default();
    };
    let hwmon_dir = sys_root.join("class/hwmon");
    let Some(entries) = sorted_dir_entries(&hwmon_dir) else {
        return Sensors::default();
    };

    let cpu_hwmon_path = read_hwmon_cpu_temperature(&tree, &hwmon_dir).map(|(path, _)| path);
    let drm_hwmon_paths = collect_drm_hwmon_paths(sys_root);

    let mut temperatures = Vec::new();
    let mut fans = Vec::new();

    for path in entries {
        let Some(chip) = tree.read_trimmed(&path.join("name")) else {
            continue;
        };
        let chip_lower = chip.to_ascii_lowercase();
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());

        // Never repeat listed graphics card sensors or fans.
        if drm_hwmon_paths.contains(&canon) || is_gpu_hwmon_driver(&chip_lower) {
            continue;
        }

        if fans.len() < MAX_SENSOR_FANS {
            for (label, rpm) in read_hwmon_fans(&tree, &path) {
                if fans.len() >= MAX_SENSOR_FANS {
                    break;
                }
                fans.push(FanSensor {
                    chip: chip.clone(),
                    label,
                    rpm,
                });
            }
        }

        // Skip dedicated CPU chips and whichever chip was chosen for `cpu.temperature_c`.
        let is_cpu_chip = is_dedicated_cpu_hwmon(&chip_lower)
            || cpu_hwmon_path.as_ref().is_some_and(|p| p == &canon);
        if is_cpu_chip || temperatures.len() >= MAX_SENSOR_TEMPERATURES {
            continue;
        }

        let kind = classify_hwmon_sensor_kind(&chip);
        if chip_lower == "nvme" {
            let (dev_chip, model) = resolve_nvme_identity(&tree, &path);
            let effective_chip = dev_chip.unwrap_or_else(|| chip.clone());
            let readings = read_hwmon_temps(&tree, &path);
            let has_composite = readings.iter().any(|(label, _)| {
                label
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case("composite"))
            });
            for (label, temp) in readings {
                if has_composite
                    && !label
                        .as_deref()
                        .is_some_and(|l| l.eq_ignore_ascii_case("composite"))
                {
                    continue;
                }
                if temperatures.len() >= MAX_SENSOR_TEMPERATURES {
                    break;
                }
                let effective_label = if has_composite {
                    model.clone().or(label)
                } else {
                    label.or_else(|| model.clone())
                };
                temperatures.push(TemperatureSensor {
                    chip: effective_chip.clone(),
                    label: effective_label,
                    kind,
                    temperature_c: round1(temp),
                });
            }
            continue;
        }
        for (label, temp) in read_hwmon_temps(&tree, &path) {
            if temperatures.len() >= MAX_SENSOR_TEMPERATURES {
                break;
            }
            temperatures.push(TemperatureSensor {
                chip: chip.clone(),
                label,
                kind,
                temperature_c: round1(temp),
            });
        }
    }

    Sensors { temperatures, fans }
}

/// Resolves an NVMe hwmon directory's parent controller name (e.g. `nvme0`) and drive model
/// string (`<hwmon>/device/model`) when present inside the sysfs tree.
fn resolve_nvme_identity(tree: &SysfsTree, hwmon_path: &Path) -> (Option<String>, Option<String>) {
    let device_path = hwmon_path.join("device");
    let dev_chip = fs::canonicalize(&device_path)
        .ok()
        .filter(|resolved| resolved.starts_with(&tree.canon_root))
        .and_then(|resolved| {
            let name = resolved.file_name()?.to_str()?;
            name.starts_with("nvme").then(|| name.to_owned())
        });
    let model = tree
        .read_trimmed(&device_path.join("model"))
        .and_then(|raw| {
            let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            (!normalized.is_empty()).then_some(normalized)
        });
    (dev_chip, model)
}

// ── Linux sysfs: power_supply (battery) ──────────────────────────────────────────────────────

/// Read system battery information from a Linux sysfs root (`<sys_root>/class/power_supply`).
///
/// Device batteries (`scope = Device`, such as a wireless mouse or keyboard) are ignored.
pub fn read_linux_battery(sys_root: &Path) -> Option<Battery> {
    let tree = SysfsTree::open(sys_root)?;
    let ps_dir = sys_root.join("class/power_supply");
    let entries = sorted_dir_entries(&ps_dir)?;

    let mut mains_online: Option<bool> = None;
    let mut batteries: Vec<LinuxBatterySample> = Vec::new();

    for path in entries {
        let Some(kind) = tree.read_trimmed(&path.join("type")) else {
            continue;
        };
        if kind.eq_ignore_ascii_case("Mains") {
            if let Some(online) = tree.read_trimmed(&path.join("online")) {
                if online == "1" {
                    mains_online = Some(true);
                } else if online == "0" && mains_online != Some(true) {
                    mains_online = Some(false);
                }
            }
            continue;
        }
        if !kind.eq_ignore_ascii_case("Battery") {
            continue;
        }
        // Ignore peripheral batteries (mouse, keyboard, headphones).
        if let Some(scope) = tree.read_trimmed(&path.join("scope"))
            && scope.eq_ignore_ascii_case("Device")
        {
            continue;
        }
        if let Some(present) = tree.read_trimmed(&path.join("present"))
            && present == "0"
        {
            continue;
        }
        if let Some(sample) = read_single_linux_battery(&tree, &path) {
            batteries.push(sample);
        }
    }

    if batteries.is_empty() {
        return None;
    }

    // Combine multiple system batteries weighted by full energy when available, else average.
    let total_weight: u64 = batteries.iter().filter_map(|b| b.weight).sum();
    let percent = if total_weight > 0 && batteries.iter().all(|b| b.weight.is_some()) {
        let weighted: u128 = batteries
            .iter()
            .map(|b| u128::from(b.percent) * u128::from(b.weight.unwrap_or(0)))
            .sum();
        let pct = (weighted + u128::from(total_weight) / 2) / u128::from(total_weight);
        u8::try_from(pct.min(100)).unwrap_or(100)
    } else {
        let sum: u64 = batteries.iter().map(|b| u64::from(b.percent)).sum();
        let count = batteries.len() as u64;
        u8::try_from(((sum + count / 2) / count).min(100)).unwrap_or(100)
    };

    let state = if batteries.iter().any(|b| b.state == BatteryState::Charging) {
        BatteryState::Charging
    } else if batteries
        .iter()
        .any(|b| b.state == BatteryState::Discharging)
    {
        BatteryState::Discharging
    } else if batteries.iter().all(|b| b.state == BatteryState::Full) {
        BatteryState::Full
    } else {
        BatteryState::Unknown
    };

    let on_ac = mains_online.or(match state {
        BatteryState::Charging | BatteryState::Full => Some(true),
        BatteryState::Discharging => Some(false),
        BatteryState::Unknown => None,
    });

    let time_left_s = combine_battery_time_left(&batteries, state);

    Some(Battery {
        percent,
        state,
        on_ac,
        time_left_s,
    })
}

struct LinuxBatterySample {
    percent: u8,
    state: BatteryState,
    weight: Option<u64>,
    time_left_s: Option<u64>,
}

fn read_single_linux_battery(tree: &SysfsTree, dir: &Path) -> Option<LinuxBatterySample> {
    let energy_now = tree.read_u64(&dir.join("energy_now"));
    let energy_full = tree.read_u64(&dir.join("energy_full")).filter(|&v| v > 0);
    let charge_now = tree.read_u64(&dir.join("charge_now"));
    let charge_full = tree.read_u64(&dir.join("charge_full")).filter(|&v| v > 0);

    let percent = if let Some(cap) = tree.read_u64(&dir.join("capacity")) {
        u8::try_from(cap.min(100)).ok()?
    } else if let (Some(now), Some(full)) = (energy_now, energy_full) {
        let pct = (u128::from(now) * 100 + u128::from(full) / 2) / u128::from(full);
        u8::try_from(pct.min(100)).ok()?
    } else if let (Some(now), Some(full)) = (charge_now, charge_full) {
        let pct = (u128::from(now) * 100 + u128::from(full) / 2) / u128::from(full);
        u8::try_from(pct.min(100)).ok()?
    } else {
        return None;
    };

    let status_raw = tree.read_trimmed(&dir.join("status")).unwrap_or_default();
    let state = match status_raw.to_ascii_lowercase().as_str() {
        "charging" => BatteryState::Charging,
        "discharging" => BatteryState::Discharging,
        "full" => BatteryState::Full,
        _ => BatteryState::Unknown,
    };

    let time_left_s = match state {
        BatteryState::Discharging => tree
            .read_u64(&dir.join("time_to_empty_now"))
            .filter(|&v| v > 0)
            .or_else(|| {
                let power = tree.read_u64(&dir.join("power_now")).filter(|&v| v > 0)?;
                let now = energy_now?;
                let secs = (u128::from(now) * 3600) / u128::from(power);
                u64::try_from(secs).ok().filter(|&v| v > 0)
            })
            .or_else(|| {
                let current = tree.read_u64(&dir.join("current_now")).filter(|&v| v > 0)?;
                let now = charge_now?;
                let secs = (u128::from(now) * 3600) / u128::from(current);
                u64::try_from(secs).ok().filter(|&v| v > 0)
            }),
        BatteryState::Charging => tree
            .read_u64(&dir.join("time_to_full_now"))
            .filter(|&v| v > 0)
            .or_else(|| {
                let power = tree.read_u64(&dir.join("power_now")).filter(|&v| v > 0)?;
                let (now, full) = (energy_now?, energy_full?);
                let remaining = full.saturating_sub(now);
                let secs = (u128::from(remaining) * 3600) / u128::from(power);
                u64::try_from(secs).ok().filter(|&v| v > 0)
            })
            .or_else(|| {
                let current = tree.read_u64(&dir.join("current_now")).filter(|&v| v > 0)?;
                let (now, full) = (charge_now?, charge_full?);
                let remaining = full.saturating_sub(now);
                let secs = (u128::from(remaining) * 3600) / u128::from(current);
                u64::try_from(secs).ok().filter(|&v| v > 0)
            }),
        BatteryState::Full | BatteryState::Unknown => None,
    };

    Some(LinuxBatterySample {
        percent,
        state,
        weight: energy_full.or(charge_full),
        time_left_s,
    })
}

fn combine_battery_time_left(batteries: &[LinuxBatterySample], state: BatteryState) -> Option<u64> {
    if !matches!(state, BatteryState::Charging | BatteryState::Discharging) {
        return None;
    }
    let mut total: u64 = 0;
    let mut any = false;
    for batt in batteries {
        if let Some(secs) = batt.time_left_s {
            total = total.saturating_add(secs);
            any = true;
        }
    }
    any.then_some(total).filter(|&v| v > 0)
}

// ── Linux sysfs: drm (non-NVIDIA GPUs) ───────────────────────────────────────────────────────

/// Detailed Linux DRM graphics card scan result, including diagnostic flags for `unreported`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinuxDrmReport {
    /// Discovered DRM graphics cards.
    pub gpus: Vec<Gpu>,
    /// Total number of DRM cards currently runtime-suspended (static facts only).
    pub asleep_cards: usize,
    /// Total number of DRM cards with PCI vendor `nvidia`.
    pub nvidia_cards: usize,
    /// Number of NVIDIA DRM cards currently runtime-suspended.
    pub asleep_nvidia_cards: usize,
    /// Number of non-NVIDIA DRM cards currently runtime-suspended.
    pub asleep_other_cards: usize,
    /// Whether an active Intel DRM card had no `gpu_busy_percent` file.
    pub intel_without_busy: bool,
    /// Whether any DRM card has PCI vendor `nvidia`.
    pub has_nvidia_card: bool,
}

impl LinuxDrmReport {
    /// Returns `true` when DRM sees at least one NVIDIA card and every NVIDIA card is currently
    /// runtime-suspended, so polling must skip `nvidia-smi` to avoid waking the discrete GPU.
    pub fn all_nvidia_asleep(&self) -> bool {
        self.nvidia_cards > 0 && self.asleep_nvidia_cards == self.nvidia_cards
    }
}

/// Read graphics cards from a Linux sysfs root (`<sys_root>/class/drm`).
///
/// Cards whose PCI runtime power state (`power/runtime_status`) is `suspended` are reported with
/// only their static facts (`id`, `name`, and `vendor`) so polling never wakes a sleeping discrete
/// GPU.
pub fn read_linux_drm_gpus(sys_root: &Path) -> Vec<Gpu> {
    read_linux_drm_report(sys_root).gpus
}

/// Read graphics cards and diagnostic flags from a Linux sysfs root (`<sys_root>/class/drm`).
pub fn read_linux_drm_report(sys_root: &Path) -> LinuxDrmReport {
    let Some(tree) = SysfsTree::open(sys_root) else {
        return LinuxDrmReport::default();
    };
    let drm_dir = sys_root.join("class/drm");
    let Some(entries) = sorted_dir_entries(&drm_dir) else {
        return LinuxDrmReport::default();
    };

    let mut report = LinuxDrmReport::default();
    for card_path in entries {
        let Some(name) = card_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(num) = name.strip_prefix("card") else {
            continue;
        };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }

        let device_dir = card_path.join("device");
        let Some(vendor_raw) = tree.read_trimmed(&device_dir.join("vendor")) else {
            continue;
        };
        let vendor = pci_vendor_name(&vendor_raw);
        let gpu_name = read_drm_gpu_name(&tree, &device_dir, vendor.as_deref());
        let id = format!("drm:{name}");
        let is_nvidia = vendor.as_deref() == Some("nvidia");

        if is_nvidia {
            report.has_nvidia_card = true;
            report.nvidia_cards += 1;
        }

        // Skip dynamic metrics when the card is runtime-suspended so polling never wakes it.
        if let Some(status) = tree.read_trimmed(&device_dir.join("power/runtime_status"))
            && status.eq_ignore_ascii_case("suspended")
        {
            report.asleep_cards += 1;
            if is_nvidia {
                report.asleep_nvidia_cards += 1;
            } else {
                report.asleep_other_cards += 1;
            }
            report.gpus.push(Gpu {
                id,
                name: gpu_name,
                vendor,
                memory_total: None,
                memory_used: None,
                memory_shared: false,
                utilization_pct: None,
                temperature_c: None,
                power_w: None,
                fan_pct: None,
                fan_rpm: None,
            });
            continue;
        }

        let utilization_pct = tree
            .read_u64(&device_dir.join("gpu_busy_percent"))
            .filter(|&v| v <= 100)
            .map(|v| round1(v as f64));
        if vendor.as_deref() == Some("intel") && utilization_pct.is_none() {
            report.intel_without_busy = true;
        }
        let vram_total = tree
            .read_u64(&device_dir.join("mem_info_vram_total"))
            .filter(|&v| v > 0);
        let vram_used = tree.read_u64(&device_dir.join("mem_info_vram_used"));
        let gtt_used = tree.read_u64(&device_dir.join("mem_info_gtt_used"));

        let (temperature_c, power_w, fan_pct, fan_rpm, is_amd_apu) =
            read_drm_hwmon(&tree, &device_dir.join("hwmon"));
        let is_root_bus = is_root_pci_bus_device(&tree, &device_dir);
        let memory_shared = match vendor.as_deref() {
            Some("intel") => is_root_bus,
            Some("amd") => is_amd_apu || is_root_bus,
            Some("apple") => vram_total.is_none(),
            _ => false,
        };
        let (memory_total, memory_used) = if memory_shared {
            let shared_used = match (vram_used, gtt_used) {
                (Some(v), Some(g)) => Some(v.saturating_add(g)),
                (v, g) => v.or(g),
            };
            (None, shared_used)
        } else {
            (vram_total, vram_total.and(vram_used))
        };

        report.gpus.push(Gpu {
            id,
            name: gpu_name,
            vendor,
            memory_total,
            memory_used,
            memory_shared,
            utilization_pct,
            temperature_c,
            power_w,
            fan_pct,
            fan_rpm,
        });
    }
    report
}

/// Returns `true` when `<device>/uevent` places the card directly on PCI bus `0000:00:` (root
/// bus), which identifies integrated Intel GPUs (`0000:00:02.0`) and pre-Zen AMD APUs without
/// misclassifying discrete cards sitting behind a PCIe bridge.
fn is_root_pci_bus_device(tree: &SysfsTree, device_dir: &Path) -> bool {
    let Some(uevent) = tree.read_trimmed(&device_dir.join("uevent")) else {
        return false;
    };
    for line in uevent.lines() {
        if let Some(slot) = line.trim().strip_prefix("PCI_SLOT_NAME=") {
            return slot.to_ascii_lowercase().starts_with("0000:00:");
        }
    }
    false
}

fn pci_vendor_name(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let known = match lower.as_str() {
        "0x10de" => "nvidia",
        "0x1002" => "amd",
        "0x8086" => "intel",
        "0x106b" => "apple",
        "0x1414" => "microsoft",
        "0x1af4" => "virtio",
        "0x15ad" => "vmware",
        "" => return None,
        other => return Some(other.to_owned()),
    };
    Some(known.to_owned())
}

fn read_drm_gpu_name(tree: &SysfsTree, device_dir: &Path, vendor: Option<&str>) -> String {
    if let Some(product) = tree.read_trimmed(&device_dir.join("product_name"))
        && !product.is_empty()
    {
        return product;
    }
    match vendor {
        Some("amd") => "AMD GPU".to_owned(),
        Some("intel") => "Intel GPU".to_owned(),
        Some("nvidia") => "NVIDIA GPU".to_owned(),
        Some("apple") => "Apple GPU".to_owned(),
        Some(other) => format!("{other} GPU"),
        None => "GPU".to_owned(),
    }
}

fn read_drm_hwmon(
    tree: &SysfsTree,
    hwmon_dir: &Path,
) -> (Option<f64>, Option<f64>, Option<f64>, Option<u32>, bool) {
    let Some(entries) = sorted_dir_entries(hwmon_dir) else {
        return (None, None, None, None, false);
    };
    let mut max_temp: Option<f64> = None;
    let mut power_w: Option<f64> = None;
    let mut fan_rpm: Option<u32> = None;
    let mut fan_pct: Option<f64> = None;
    let mut is_amd_apu = false;

    for dir in entries {
        // Linux `amdgpu` exposes `vddnb` (northbridge/SoC rail) only when `AMD_IS_APU` is set.
        if !is_amd_apu {
            for label_file in ["in1_label", "in0_label"] {
                if tree
                    .read_trimmed(&dir.join(label_file))
                    .is_some_and(|l| l.eq_ignore_ascii_case("vddnb"))
                {
                    is_amd_apu = true;
                    break;
                }
            }
        }
        for (_, temp) in read_hwmon_temps(tree, &dir) {
            max_temp = Some(max_temp.map_or(temp, |prev| prev.max(temp)));
        }
        if power_w.is_none() {
            let microwatts = tree
                .read_u64(&dir.join("power1_average"))
                .or_else(|| tree.read_u64(&dir.join("power1_input")));
            if let Some(uw) = microwatts {
                let watts = (uw as f64) / 1_000_000.0;
                if watts.is_finite() && (0.0..2000.0).contains(&watts) {
                    power_w = Some(round1(watts));
                }
            }
        }
        if fan_rpm.is_none() {
            if let Some(rpm) = tree
                .read_u64(&dir.join("fan1_input"))
                .and_then(|v| u32::try_from(v).ok())
            {
                fan_rpm = Some(rpm);
            } else if fan_pct.is_none()
                && let Some(pwm) = tree.read_u64(&dir.join("pwm1"))
            {
                let max = tree.read_u64(&dir.join("pwm1_max")).unwrap_or(255);
                if max > 0 && pwm <= max {
                    fan_pct = Some(round1((pwm as f64 / max as f64) * 100.0).clamp(0.0, 100.0));
                }
            }
        }
    }

    // Prefer rpm when both were seen on separate hwmon subdirs; keep pct only when rpm is absent.
    if fan_rpm.is_some() {
        fan_pct = None;
    }

    (max_temp.map(round1), power_w, fan_pct, fan_rpm, is_amd_apu)
}

pub(super) fn sorted_dir_entries(dir: &Path) -> Option<Vec<PathBuf>> {
    let entries = fs::read_dir(dir).ok()?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    Some(paths)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::hardware::{merge_gpus, parse_nvidia_gpus};

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn hwmon_fixture_prefers_cpu_package_and_ignores_malformed_values() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "class/hwmon/hwmon0/name", "nvme\n");
        write(dir.path(), "class/hwmon/hwmon0/temp1_input", "78000\n");
        write(dir.path(), "class/hwmon/hwmon1/name", "coretemp\n");
        write(
            dir.path(),
            "class/hwmon/hwmon1/temp1_label",
            "Package id 0\n",
        );
        write(dir.path(), "class/hwmon/hwmon1/temp1_input", "64500\n");
        write(dir.path(), "class/hwmon/hwmon1/temp2_label", "Core 0\n");
        write(dir.path(), "class/hwmon/hwmon1/temp2_input", "61000\n");
        write(dir.path(), "class/hwmon/hwmon1/temp3_input", "not-a-num\n");

        assert_eq!(read_linux_cpu_temperature(dir.path()), Some(64.5));
    }

    #[test]
    fn hwmon_fixture_reads_amd_k10temp_and_thermal_zone_fallback() {
        let amd = tempfile::tempdir().unwrap();
        write(amd.path(), "class/hwmon/hwmon0/name", "acpitz\n");
        write(amd.path(), "class/hwmon/hwmon0/temp1_input", "40000\n");
        write(amd.path(), "class/hwmon/hwmon1/name", "k10temp\n");
        write(amd.path(), "class/hwmon/hwmon1/temp1_label", "Tctl\n");
        write(amd.path(), "class/hwmon/hwmon1/temp1_input", "72375\n");
        write(amd.path(), "class/hwmon/hwmon1/temp2_label", "Tccd1\n");
        write(amd.path(), "class/hwmon/hwmon1/temp2_input", "69000\n");
        assert_eq!(read_linux_cpu_temperature(amd.path()), Some(72.4));

        let tz = tempfile::tempdir().unwrap();
        write(
            tz.path(),
            "class/thermal/thermal_zone0/type",
            "cpu-thermal\n",
        );
        write(tz.path(), "class/thermal/thermal_zone0/temp", "51200\n");
        assert_eq!(read_linux_cpu_temperature(tz.path()), Some(51.2));

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(read_linux_cpu_temperature(empty.path()), None);
    }

    #[test]
    fn hwmon_sensors_read_fans_and_classify_other_temperatures_without_repeating_cpu_or_gpu() {
        let dir = tempfile::tempdir().unwrap();
        // CPU package chip: excluded from sensors.temperatures.
        write(dir.path(), "class/hwmon/hwmon0/name", "k10temp\n");
        write(dir.path(), "class/hwmon/hwmon0/temp1_label", "Tctl\n");
        write(dir.path(), "class/hwmon/hwmon0/temp1_input", "65000\n");

        // GPU chip: excluded from both sensors.temperatures and sensors.fans.
        write(dir.path(), "class/hwmon/hwmon1/name", "amdgpu\n");
        write(dir.path(), "class/hwmon/hwmon1/temp1_input", "55000\n");
        write(dir.path(), "class/hwmon/hwmon1/fan1_input", "1800\n");

        // NVMe disk temperature (chip with no fans).
        write(dir.path(), "class/hwmon/hwmon2/name", "nvme\n");
        write(dir.path(), "class/hwmon/hwmon2/temp1_label", "Composite\n");
        write(dir.path(), "class/hwmon/hwmon2/temp1_input", "42500\n");

        // Super I/O board chip: two fans (one labeled, one unlabeled at 0 rpm) + board temp.
        write(dir.path(), "class/hwmon/hwmon3/name", "nct6775\n");
        write(dir.path(), "class/hwmon/hwmon3/fan1_label", "Chassis 1\n");
        write(dir.path(), "class/hwmon/hwmon3/fan1_input", "1150\n");
        write(dir.path(), "class/hwmon/hwmon3/fan2_input", "0\n");
        write(dir.path(), "class/hwmon/hwmon3/temp1_label", "SYSTIN\n");
        write(dir.path(), "class/hwmon/hwmon3/temp1_input", "36000\n");

        // Unknown sensor chip -> "other".
        write(dir.path(), "class/hwmon/hwmon4/name", "custom_sensor\n");
        write(dir.path(), "class/hwmon/hwmon4/temp1_input", "31200\n");

        let sensors = read_linux_sensors(dir.path());
        assert_eq!(
            sensors.fans,
            vec![
                FanSensor {
                    chip: "nct6775".to_owned(),
                    label: Some("Chassis 1".to_owned()),
                    rpm: 1150,
                },
                FanSensor {
                    chip: "nct6775".to_owned(),
                    label: None,
                    rpm: 0,
                },
            ]
        );
        assert_eq!(
            sensors.temperatures,
            vec![
                TemperatureSensor {
                    chip: "nvme".to_owned(),
                    label: Some("Composite".to_owned()),
                    kind: SensorKind::Disk,
                    temperature_c: 42.5,
                },
                TemperatureSensor {
                    chip: "nct6775".to_owned(),
                    label: Some("SYSTIN".to_owned()),
                    kind: SensorKind::Board,
                    temperature_c: 36.0,
                },
                TemperatureSensor {
                    chip: "custom_sensor".to_owned(),
                    label: None,
                    kind: SensorKind::Other,
                    temperature_c: 31.2,
                },
            ]
        );
    }

    #[test]
    fn hwmon_sensors_caps_temperatures_at_16_and_fans_at_8() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "class/hwmon/hwmon0/name", "nct6775\n");
        for i in 1..=20 {
            write(
                dir.path(),
                &format!("class/hwmon/hwmon0/temp{i}_input"),
                "40000\n",
            );
        }
        for i in 1..=12 {
            write(
                dir.path(),
                &format!("class/hwmon/hwmon0/fan{i}_input"),
                &format!("{}\n", i * 100),
            );
        }
        let sensors = read_linux_sensors(dir.path());
        assert_eq!(sensors.temperatures.len(), 16);
        assert_eq!(sensors.fans.len(), 8);
        // Natural numeric order (fan1..fan8, not fan1, fan10, fan11...).
        assert_eq!(sensors.fans[0].rpm, 100);
        assert_eq!(sensors.fans[1].rpm, 200);
        assert_eq!(sensors.fans[7].rpm, 800);
    }

    #[test]
    fn power_supply_fixture_reads_battery_and_ignores_peripheral_devices() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "class/power_supply/hid-mouse/type", "Battery\n");
        write(dir.path(), "class/power_supply/hid-mouse/scope", "Device\n");
        write(dir.path(), "class/power_supply/hid-mouse/capacity", "12\n");
        write(
            dir.path(),
            "class/power_supply/hid-mouse/status",
            "Discharging\n",
        );

        write(dir.path(), "class/power_supply/AC/type", "Mains\n");
        write(dir.path(), "class/power_supply/AC/online", "0\n");
        write(dir.path(), "class/power_supply/BAT0/type", "Battery\n");
        write(dir.path(), "class/power_supply/BAT0/present", "1\n");
        write(dir.path(), "class/power_supply/BAT0/capacity", "62\n");
        write(
            dir.path(),
            "class/power_supply/BAT0/status",
            "Discharging\n",
        );
        write(
            dir.path(),
            "class/power_supply/BAT0/energy_now",
            "40000000\n",
        );
        write(
            dir.path(),
            "class/power_supply/BAT0/energy_full",
            "64000000\n",
        );
        write(
            dir.path(),
            "class/power_supply/BAT0/power_now",
            "10000000\n",
        );

        assert_eq!(
            read_linux_battery(dir.path()),
            Some(Battery {
                percent: 62,
                state: BatteryState::Discharging,
                on_ac: Some(false),
                time_left_s: Some(14400),
            })
        );
    }

    #[test]
    fn power_supply_fixture_absent_or_malformed_returns_none() {
        let desktop = tempfile::tempdir().unwrap();
        write(desktop.path(), "class/power_supply/AC/type", "Mains\n");
        write(desktop.path(), "class/power_supply/AC/online", "1\n");
        assert_eq!(read_linux_battery(desktop.path()), None);

        let bad = tempfile::tempdir().unwrap();
        write(bad.path(), "class/power_supply/BAT0/type", "Battery\n");
        write(bad.path(), "class/power_supply/BAT0/capacity", "oops\n");
        assert_eq!(read_linux_battery(bad.path()), None);
    }

    #[test]
    fn drm_fixture_reads_amd_fans_rpm_and_pwm_and_intel_and_nvidia_flags() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "class/drm/card0-DP-1/status", "connected\n");

        // AMD card 0 with fan1_input (rpm).
        write(dir.path(), "class/drm/card0/device/vendor", "0x1002\n");
        write(
            dir.path(),
            "class/drm/card0/device/product_name",
            "Radeon RX 7900 XTX\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/gpu_busy_percent",
            "42\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/mem_info_vram_total",
            "25769803776\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/mem_info_vram_used",
            "4294967296\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/hwmon/hwmon3/temp1_input",
            "58000\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/hwmon/hwmon3/power1_average",
            "115400000\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/hwmon/hwmon3/fan1_input",
            "1450\n",
        );

        // AMD card 1 with only pwm1 / pwm1_max.
        write(dir.path(), "class/drm/card1/device/vendor", "0x1002\n");
        write(
            dir.path(),
            "class/drm/card1/device/product_name",
            "Radeon RX 7600\n",
        );
        write(
            dir.path(),
            "class/drm/card1/device/hwmon/hwmon4/pwm1",
            "102\n",
        );
        write(
            dir.path(),
            "class/drm/card1/device/hwmon/hwmon4/pwm1_max",
            "255\n",
        );

        // Intel iGPU with no busy file.
        write(dir.path(), "class/drm/card2/device/vendor", "0x8086\n");
        // NVIDIA card in DRM (deduplicated when nvidia-smi also reports).
        write(dir.path(), "class/drm/card3/device/vendor", "0x10de\n");

        let report = read_linux_drm_report(dir.path());
        assert_eq!(report.gpus.len(), 4);
        assert!(report.intel_without_busy);
        assert!(report.has_nvidia_card);
        assert_eq!(report.asleep_cards, 0);

        assert_eq!(
            report.gpus[0],
            Gpu {
                id: "drm:card0".to_owned(),
                name: "Radeon RX 7900 XTX".to_owned(),
                vendor: Some("amd".to_owned()),
                memory_total: Some(25_769_803_776),
                memory_used: Some(4_294_967_296),
                memory_shared: false,
                utilization_pct: Some(42.0),
                temperature_c: Some(58.0),
                power_w: Some(115.4),
                fan_pct: None,
                fan_rpm: Some(1450),
            }
        );
        assert_eq!(report.gpus[1].id, "drm:card1");
        assert_eq!(report.gpus[1].fan_rpm, None);
        assert_eq!(report.gpus[1].fan_pct, Some(40.0));
        assert_eq!(report.gpus[2].id, "drm:card2");
        assert_eq!(report.gpus[2].vendor.as_deref(), Some("intel"));

        let nvidia =
            parse_nvidia_gpus("NVIDIA GeForce RTX 4070, 12282, 9120, 69, 68, 245.50, 45\n");
        let merged = merge_gpus(nvidia, report.gpus);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].id, "nvidia:0");
        assert_eq!(merged[0].fan_pct, Some(45.0));
        assert_eq!(merged[1].id, "drm:card0");
        assert_eq!(merged[2].id, "drm:card1");
        assert_eq!(merged[3].id, "drm:card2");
    }

    #[test]
    fn drm_fixture_skips_dynamic_reads_for_runtime_suspended_gpu() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "class/drm/card0/device/vendor", "0x8086\n");
        write(
            dir.path(),
            "class/drm/card0/device/power/runtime_status",
            "active\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/gpu_busy_percent",
            "15\n",
        );

        write(dir.path(), "class/drm/card1/device/vendor", "0x1002\n");
        write(
            dir.path(),
            "class/drm/card1/device/product_name",
            "Radeon RX 7600M\n",
        );
        write(
            dir.path(),
            "class/drm/card1/device/power/runtime_status",
            "suspended\n",
        );
        write(
            dir.path(),
            "class/drm/card1/device/gpu_busy_percent",
            "99\n",
        );
        write(
            dir.path(),
            "class/drm/card1/device/mem_info_vram_total",
            "8589934592\n",
        );
        write(
            dir.path(),
            "class/drm/card1/device/mem_info_vram_used",
            "1073741824\n",
        );
        write(
            dir.path(),
            "class/drm/card1/device/hwmon/hwmon4/temp1_input",
            "65000\n",
        );

        let report = read_linux_drm_report(dir.path());
        assert_eq!(report.asleep_cards, 1);
        assert_eq!(report.gpus.len(), 2);
        assert_eq!(report.gpus[0].vendor.as_deref(), Some("intel"));
        assert_eq!(report.gpus[0].utilization_pct, Some(15.0));
        assert_eq!(
            report.gpus[1],
            Gpu {
                id: "drm:card1".to_owned(),
                name: "Radeon RX 7600M".to_owned(),
                vendor: Some("amd".to_owned()),
                memory_total: None,
                memory_used: None,
                memory_shared: false,
                utilization_pct: None,
                temperature_c: None,
                power_w: None,
                fan_pct: None,
                fan_rpm: None,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn hwmon_nvme_uses_distinct_controller_names_models_and_composite_only() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "devices/nvme0/model",
            "Storage Drive Alpha   \n",
        );
        write(dir.path(), "devices/nvme1/model", "Storage Drive Beta\n");

        write(dir.path(), "class/hwmon/hwmon0/name", "nvme\n");
        std::os::unix::fs::symlink(
            dir.path().join("devices/nvme0"),
            dir.path().join("class/hwmon/hwmon0/device"),
        )
        .unwrap();
        write(dir.path(), "class/hwmon/hwmon0/temp1_label", "Composite\n");
        write(dir.path(), "class/hwmon/hwmon0/temp1_input", "39000\n");
        write(dir.path(), "class/hwmon/hwmon0/temp2_label", "Sensor 1\n");
        write(dir.path(), "class/hwmon/hwmon0/temp2_input", "41000\n");
        write(dir.path(), "class/hwmon/hwmon0/temp3_label", "Sensor 2\n");
        write(dir.path(), "class/hwmon/hwmon0/temp3_input", "43000\n");

        write(dir.path(), "class/hwmon/hwmon1/name", "nvme\n");
        std::os::unix::fs::symlink(
            dir.path().join("devices/nvme1"),
            dir.path().join("class/hwmon/hwmon1/device"),
        )
        .unwrap();
        write(dir.path(), "class/hwmon/hwmon1/temp1_label", "Composite\n");
        write(dir.path(), "class/hwmon/hwmon1/temp1_input", "44500\n");
        write(dir.path(), "class/hwmon/hwmon1/temp2_label", "Sensor 1\n");
        write(dir.path(), "class/hwmon/hwmon1/temp2_input", "46000\n");

        let sensors = read_linux_sensors(dir.path());
        assert_eq!(
            sensors.temperatures,
            vec![
                TemperatureSensor {
                    chip: "nvme0".to_owned(),
                    label: Some("Storage Drive Alpha".to_owned()),
                    kind: SensorKind::Disk,
                    temperature_c: 39.0,
                },
                TemperatureSensor {
                    chip: "nvme1".to_owned(),
                    label: Some("Storage Drive Beta".to_owned()),
                    kind: SensorKind::Disk,
                    temperature_c: 44.5,
                },
            ]
        );
    }

    #[test]
    fn drm_fixture_marks_integrated_amd_and_intel_gpus_as_shared_memory() {
        let dir = tempfile::tempdir().unwrap();
        // AMD APU: exposes vddnb in hwmon + carve-out VRAM + GTT.
        write(dir.path(), "class/drm/card0/device/vendor", "0x1002\n");
        write(
            dir.path(),
            "class/drm/card0/device/mem_info_vram_total",
            "2147483648\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/mem_info_vram_used",
            "16000000\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/mem_info_gtt_used",
            "14000000\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/hwmon/hwmon0/in1_label",
            "vddnb\n",
        );

        // Intel integrated GPU on root PCI bus 0000:00:02.0.
        write(dir.path(), "class/drm/card1/device/vendor", "0x8086\n");
        write(
            dir.path(),
            "class/drm/card1/device/uevent",
            "DRIVER=i915\nPCI_SLOT_NAME=0000:00:02.0\n",
        );

        // Discrete Intel Arc card behind a PCIe bridge on bus 03.
        write(dir.path(), "class/drm/card2/device/vendor", "0x8086\n");
        write(
            dir.path(),
            "class/drm/card2/device/uevent",
            "DRIVER=xe\nPCI_SLOT_NAME=0000:03:00.0\n",
        );

        let report = read_linux_drm_report(dir.path());
        assert_eq!(report.gpus.len(), 3);
        assert!(report.gpus[0].memory_shared);
        assert_eq!(report.gpus[0].memory_total, None);
        assert_eq!(report.gpus[0].memory_used, Some(30_000_000));

        assert!(report.gpus[1].memory_shared);
        assert_eq!(report.gpus[1].memory_total, None);

        assert!(!report.gpus[2].memory_shared);
    }
}
