//! Optional hardware probes: processor temperature, graphics cards, fans and other sensors,
//! battery, and per-process graphics memory.
//!
//! Every source is probed independently with a one-second limit and run side by side with the
//! others: a missing, malformed, or slow source leaves its fields out and never fails or delays
//! the caller.
//!
//! All probes accept their sysfs root directory or command as parameters so tests exercise every
//! parser and timeout rule against fixture trees and recorded output rather than the host machine.

mod linux;
mod macos;
mod nvidia;
mod windows;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;

use crate::run::{RunOptions, run, run_with_survivor};
use crate::shell::CommandSpec;

pub use linux::{
    LinuxDrmReport, classify_hwmon_sensor_kind, read_linux_battery, read_linux_cpu_temperature,
    read_linux_drm_gpus, read_linux_drm_report, read_linux_sensors,
};
pub use macos::{
    default_macos_battery_command, default_macos_gpu_command, parse_macos_ioreg_gpus,
    parse_macos_pmset_batt, parse_windows_power_status,
};
pub use nvidia::{
    default_nvidia_gpu_command, default_nvidia_pmon_procs_command, parse_nvidia_gpus,
    parse_nvidia_pmon_procs,
};
pub use windows::{
    WindowsAdapter, WindowsGpuCounters, classify_windows_gpus, describe_windows_gpus,
    parse_windows_gpu_process_memory,
};

/// Default time limit for each independent hardware probe.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum number of non-CPU, non-GPU temperature entries returned under `sensors.temperatures`.
pub const MAX_SENSOR_TEMPERATURES: usize = 16;

/// Maximum number of non-GPU fan entries returned under `sensors.fans`.
pub const MAX_SENSOR_FANS: usize = 8;

const MIB: u64 = 1024 * 1024;
const PROBE_CAPTURE_LIMIT: usize = 64 * 1024;
const IOREG_CAPTURE_LIMIT: usize = 512 * 1024;
const PROBE_KILL_GRACE: Duration = Duration::from_millis(150);

/// Battery state reported by the operating system.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BatteryState {
    /// Connected to power and gaining charge.
    Charging,
    /// Running on battery power.
    Discharging,
    /// Fully charged.
    Full,
    /// Present, but the system does not report a more specific state.
    Unknown,
}

/// System battery readings, absent on machines without a battery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Battery {
    /// Charge percentage, 0 to 100.
    pub percent: u8,
    /// Current battery state.
    pub state: BatteryState,
    /// Whether external AC power is connected, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_ac: Option<bool>,
    /// Estimated seconds remaining (to empty while discharging, or to full while charging).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_left_s: Option<u64>,
}

/// One graphics card reported by `nvidia-smi`, Linux `/sys/class/drm`, or macOS `ioreg`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Gpu {
    /// Stable identifier for this card, such as `"nvidia:0"`, `"drm:card1"`, or `"apple:0"`.
    pub id: String,
    /// Model or display name.
    pub name: String,
    /// Vendor identifier such as `nvidia`, `amd`, `intel`, or `apple`, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Total dedicated graphics memory, in bytes (absent when `memory_shared` is `true`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total: Option<u64>,
    /// Graphics memory currently in use, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<u64>,
    /// Present and `true` when the card shares system memory (Apple silicon, integrated cards).
    #[serde(default, skip_serializing_if = "is_false")]
    pub memory_shared: bool,
    /// Current GPU busy percentage, 0 to 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utilization_pct: Option<f64>,
    /// GPU temperature, in degrees Celsius.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_c: Option<f64>,
    /// Current GPU power draw, in watts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_w: Option<f64>,
    /// GPU fan speed percentage, 0 to 100, when reported as a percentage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_pct: Option<f64>,
    /// GPU fan speed in revolutions per minute, when reported in RPM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_rpm: Option<u32>,
}

/// Kind of hardware component measured by an entry in `sensors.temperatures`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SensorKind {
    /// Storage drive temperature (`nvme`, `drivetemp`).
    Disk,
    /// Mainboard / chipset / ACPI zone temperature (`acpitz`, Super I/O chips).
    Board,
    /// Any other hardware temperature sensor.
    Other,
}

/// One non-CPU, non-GPU temperature reading reported under `sensors.temperatures`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TemperatureSensor {
    /// Driver or chip name, such as `nvme` or `nct6775`.
    pub chip: String,
    /// Sensor label from the driver, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Component category (`disk`, `board`, or `other`).
    pub kind: SensorKind,
    /// Temperature in degrees Celsius.
    pub temperature_c: f64,
}

/// One non-GPU fan reading reported under `sensors.fans`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FanSensor {
    /// Driver or chip name.
    pub chip: String,
    /// Fan label from the driver, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Fan speed in revolutions per minute (`0` is a real reading for a stopped fan).
    pub rpm: u32,
}

/// Additional temperature and fan readings beyond the processor package and graphics cards.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Sensors {
    /// Up to 16 temperature readings for disks, board, and other chips.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub temperatures: Vec<TemperatureSensor>,
    /// Up to 8 system/chassis fan readings (graphics card fans stay on `gpus[]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fans: Vec<FanSensor>,
}

impl Sensors {
    /// Returns `true` when neither temperatures nor fans were reported.
    pub fn is_empty(&self) -> bool {
        self.temperatures.is_empty() && self.fans.is_empty()
    }
}

/// Hardware metric that a machine could not report.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize)]
pub enum UnreportedPart {
    /// Processor package temperature.
    #[serde(rename = "cpu.temperature")]
    CpuTemperature,
    /// Graphics card utilization / busy percentage.
    #[serde(rename = "gpu.load")]
    GpuLoad,
    /// Graphics card memory usage.
    #[serde(rename = "gpu.memory")]
    GpuMemory,
    /// Graphics card temperature.
    #[serde(rename = "gpu.temperature")]
    GpuTemperature,
    /// System fan speeds.
    #[serde(rename = "fans")]
    Fans,
    /// Mounted disks / storage.
    #[serde(rename = "disks")]
    Disks,
}

/// Why a requested hardware metric was not reported.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnreportedReason {
    /// The operating system does not expose this metric through a public interface.
    NotExposed,
    /// No readable hardware sensor was found on this machine.
    NoSensor,
    /// Hardware is present, but a vendor CLI tool (such as `nvidia-smi`) is missing.
    NeedsVendorTool,
    /// The device is runtime-suspended to save power and was not woken.
    Asleep,
    /// The account Legion runs as is not permitted to read this sensor.
    NotPermitted,
    /// Another probe of the same kind is already in flight.
    Busy,
    /// The probe exceeded its time limit.
    TimedOut,
}

/// One honest entry explaining why a requested hardware reading is absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize)]
pub struct Unreported {
    /// Which metric was not reported.
    pub part: UnreportedPart,
    /// Why it was not reported.
    pub reason: UnreportedReason,
}

/// Combined result of probing processor temperature, graphics cards, sensors, and battery.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HardwareSnapshot {
    /// Processor package temperature in degrees Celsius, when reported.
    pub cpu_temperature_c: Option<f64>,
    /// Graphics cards reported by the system or driver.
    pub gpus: Vec<Gpu>,
    /// Non-CPU, non-GPU temperatures and system fans.
    pub sensors: Sensors,
    /// System battery information, when a battery is present.
    pub battery: Option<Battery>,
    /// Metrics requested for this snapshot that could not be reported, with honest reasons.
    pub unreported: Vec<Unreported>,
}

/// Which hardware probe groups to run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProbeParts {
    /// Probe processor package temperature.
    pub cpu: bool,
    /// Probe graphics cards.
    pub gpus: bool,
    /// Probe non-CPU/non-GPU temperatures and system fans.
    pub sensors: bool,
    /// Probe system battery.
    pub battery: bool,
}

impl ProbeParts {
    /// Run every hardware probe.
    pub const fn all() -> Self {
        Self {
            cpu: true,
            gpus: true,
            sensors: true,
            battery: true,
        }
    }
}

/// Parameters controlling where each hardware probe reads from and how long it may take.
#[derive(Clone, Debug)]
pub struct ProbeConfig {
    /// Root of the Linux sysfs tree (normally `/sys`).
    pub sys_root: PathBuf,
    /// Command used to query NVIDIA GPUs.
    pub nvidia_gpu_cmd: CommandSpec,
    /// Command used on macOS to query graphics accelerators (`ioreg`).
    pub macos_gpu_cmd: CommandSpec,
    /// Command used on macOS to query battery state (`pmset`).
    pub macos_battery_cmd: CommandSpec,
    /// Per-probe wall-clock timeout.
    pub timeout: Duration,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            sys_root: PathBuf::from("/sys"),
            nvidia_gpu_cmd: default_nvidia_gpu_command(),
            macos_gpu_cmd: default_macos_gpu_command(),
            macos_battery_cmd: default_macos_battery_command(),
            timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }
}

/// Outcome distinguishing a completed probe from one skipped because its single-flight slot is
/// busy or one that exceeded its wall-clock time limit.
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeOutcome<T> {
    /// The probe finished within its time limit.
    Done(T),
    /// Another probe on the same single-flight slot is currently in flight (within its limit).
    Busy,
    /// The probe exceeded its wall-clock time limit (or a prior stuck read on the slot did).
    TimedOut,
}

/// Summary status of an individual probe without its payload, used by classification helpers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeStatus {
    /// The probe completed (with or without data).
    Done,
    /// Another probe on the same slot was already in flight.
    Busy,
    /// The probe exceeded its wall-clock timeout.
    TimedOut,
}

/// Run every hardware probe concurrently, each bounded by `config.timeout`.
pub async fn probe_all(config: ProbeConfig) -> HardwareSnapshot {
    probe_selected(config, ProbeParts::all()).await
}

/// Run only the hardware probes selected by `parts`, concurrently and each bounded by
/// `config.timeout`. Unselected probes are never spawned and never contribute to `unreported`.
pub async fn probe_selected(config: ProbeConfig, parts: ProbeParts) -> HardwareSnapshot {
    probe_selected_with_slots(config, parts, ProbeSlots::global()).await
}

#[derive(Clone, Debug)]
struct ProbeSlots {
    #[cfg(target_os = "linux")]
    cpu_temp: ProbeSlot,
    #[cfg(target_os = "linux")]
    drm_gpus: ProbeSlot,
    /// `sys.procs` looks for a card that is awake while `sys.info` reads all of them.
    #[cfg(target_os = "linux")]
    drm_awake: ProbeSlot,
    #[cfg(target_os = "linux")]
    sensors: ProbeSlot,
    #[cfg(any(target_os = "linux", windows))]
    nvidia_gpu: ProbeSlot,
    #[cfg(any(target_os = "linux", windows))]
    nvidia_pmon: ProbeSlot,
    #[cfg(target_os = "macos")]
    macos_gpu: ProbeSlot,
    #[cfg(windows)]
    windows_gpu: ProbeSlot,
    #[cfg(windows)]
    windows_gpu_procs: ProbeSlot,
    #[cfg(any(target_os = "linux", windows))]
    battery: ProbeSlot,
}

impl ProbeSlots {
    fn global() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            cpu_temp: CPU_TEMP_SLOT.clone(),
            #[cfg(target_os = "linux")]
            drm_gpus: DRM_GPUS_SLOT.clone(),
            #[cfg(target_os = "linux")]
            drm_awake: DRM_AWAKE_SLOT.clone(),
            #[cfg(target_os = "linux")]
            sensors: SENSORS_SLOT.clone(),
            #[cfg(any(target_os = "linux", windows))]
            nvidia_gpu: NVIDIA_GPU_SLOT.clone(),
            #[cfg(any(target_os = "linux", windows))]
            nvidia_pmon: NVIDIA_PMON_SLOT.clone(),
            #[cfg(target_os = "macos")]
            macos_gpu: MACOS_GPU_SLOT.clone(),
            #[cfg(windows)]
            windows_gpu: WINDOWS_GPU_SLOT.clone(),
            #[cfg(windows)]
            windows_gpu_procs: WINDOWS_GPU_PROCS_SLOT.clone(),
            #[cfg(any(target_os = "linux", windows))]
            battery: BATTERY_SLOT.clone(),
        }
    }

    #[cfg(all(test, unix))]
    fn isolated() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            cpu_temp: ProbeSlot::new(),
            #[cfg(target_os = "linux")]
            drm_gpus: ProbeSlot::new(),
            #[cfg(target_os = "linux")]
            drm_awake: ProbeSlot::new(),
            #[cfg(target_os = "linux")]
            sensors: ProbeSlot::new(),
            #[cfg(any(target_os = "linux", windows))]
            nvidia_gpu: ProbeSlot::new(),
            #[cfg(any(target_os = "linux", windows))]
            nvidia_pmon: ProbeSlot::new(),
            #[cfg(target_os = "macos")]
            macos_gpu: ProbeSlot::new(),
            #[cfg(any(target_os = "linux", windows))]
            battery: ProbeSlot::new(),
        }
    }
}

async fn probe_selected_with_slots(
    config: ProbeConfig,
    parts: ProbeParts,
    slots: ProbeSlots,
) -> HardwareSnapshot {
    let timeout = config.timeout;
    let sys_for_cpu = config.sys_root.clone();
    let sys_for_drm = config.sys_root.clone();
    let sys_for_sensors = config.sys_root.clone();
    let sys_for_batt = config.sys_root;
    let nvidia_cmd = config.nvidia_gpu_cmd;
    let macos_gpu_cmd = config.macos_gpu_cmd;
    let macos_batt_cmd = config.macos_battery_cmd;
    let slots_cpu = slots.clone();
    let slots_gpus = slots.clone();
    let slots_sensors = slots.clone();
    let slots_batt = slots;

    let cpu_fut = async {
        if !parts.cpu {
            return None;
        }
        Some(probe_cpu_temp_for_os(sys_for_cpu, timeout, &slots_cpu).await)
    };
    let gpus_fut = async {
        if !parts.gpus {
            return None;
        }
        Some(probe_gpus_for_os(sys_for_drm, nvidia_cmd, macos_gpu_cmd, timeout, &slots_gpus).await)
    };
    let sensors_fut = async {
        if !parts.sensors {
            return None;
        }
        Some(probe_sensors_for_os(sys_for_sensors, timeout, &slots_sensors).await)
    };
    let batt_fut = async {
        if !parts.battery {
            return None;
        }
        probe_battery_with_slot(sys_for_batt, macos_batt_cmd, timeout, &slots_batt).await
    };

    let (cpu_res, gpus_res, sensors_res, battery) =
        tokio::join!(cpu_fut, gpus_fut, sensors_fut, batt_fut);

    let mut snap = HardwareSnapshot {
        battery,
        ..HardwareSnapshot::default()
    };

    if let Some((temp, unrep)) = cpu_res {
        snap.cpu_temperature_c = temp;
        push_unreported_unique(&mut snap.unreported, unrep);
    }
    if let Some((gpus, unrep)) = gpus_res {
        snap.gpus = gpus;
        push_unreported_unique(&mut snap.unreported, unrep);
    }
    if let Some((sensors, unrep)) = sensors_res {
        snap.sensors = sensors;
        push_unreported_unique(&mut snap.unreported, unrep);
    }

    snap
}

fn push_unreported_unique(dst: &mut Vec<Unreported>, items: impl IntoIterator<Item = Unreported>) {
    for item in items {
        if !dst.contains(&item) {
            dst.push(item);
        }
    }
}

async fn probe_cpu_temp_for_os(
    sys_root: PathBuf,
    timeout: Duration,
    slots: &ProbeSlots,
) -> (Option<f64>, Vec<Unreported>) {
    #[cfg(target_os = "linux")]
    {
        match run_guarded_probe_outcome(&slots.cpu_temp, "cpu-temp", timeout, move || {
            read_linux_cpu_temperature(&sys_root)
        })
        .await
        {
            ProbeOutcome::Done(Some(temp)) => (Some(temp), Vec::new()),
            ProbeOutcome::Done(None) => (
                None,
                vec![Unreported {
                    part: UnreportedPart::CpuTemperature,
                    reason: UnreportedReason::NoSensor,
                }],
            ),
            ProbeOutcome::Busy => (
                None,
                vec![Unreported {
                    part: UnreportedPart::CpuTemperature,
                    reason: UnreportedReason::Busy,
                }],
            ),
            ProbeOutcome::TimedOut => (
                None,
                vec![Unreported {
                    part: UnreportedPart::CpuTemperature,
                    reason: UnreportedReason::TimedOut,
                }],
            ),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (sys_root, timeout, slots);
        match macos::read_macos_cpu_temperature() {
            Some(temp) => (Some(temp), Vec::new()),
            None => (
                None,
                vec![Unreported {
                    part: UnreportedPart::CpuTemperature,
                    reason: UnreportedReason::NotExposed,
                }],
            ),
        }
    }
    #[cfg(windows)]
    {
        let _ = (sys_root, timeout, slots);
        (
            None,
            vec![Unreported {
                part: UnreportedPart::CpuTemperature,
                reason: UnreportedReason::NotExposed,
            }],
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (sys_root, timeout, slots);
        (
            None,
            vec![Unreported {
                part: UnreportedPart::CpuTemperature,
                reason: UnreportedReason::NotExposed,
            }],
        )
    }
}

async fn probe_gpus_for_os(
    sys_root: PathBuf,
    nvidia_cmd: CommandSpec,
    macos_gpu_cmd: CommandSpec,
    timeout: Duration,
    slots: &ProbeSlots,
) -> (Vec<Gpu>, Vec<Unreported>) {
    #[cfg(target_os = "linux")]
    {
        let _ = macos_gpu_cmd;
        // Read DRM first so we never wake a runtime-suspended NVIDIA dGPU with `nvidia-smi`.
        let drm_outcome =
            run_guarded_probe_outcome(&slots.drm_gpus, "drm-gpus", timeout, move || {
                Some(read_linux_drm_report(&sys_root))
            })
            .await;
        let (drm, drm_status) = match drm_outcome {
            ProbeOutcome::Done(Some(report)) => (report, ProbeStatus::Done),
            ProbeOutcome::Done(None) => (LinuxDrmReport::default(), ProbeStatus::Done),
            ProbeOutcome::Busy => (LinuxDrmReport::default(), ProbeStatus::Busy),
            ProbeOutcome::TimedOut => (LinuxDrmReport::default(), ProbeStatus::TimedOut),
        };
        // Run `nvidia-smi` only when the DRM read completed and showed at least one active
        // (non-suspended) NVIDIA card. If DRM was busy/timed out, or showed no NVIDIA cards, or
        // every NVIDIA card is runtime-suspended, skip `nvidia-smi` so polling never wakes a
        // sleeping dGPU.
        let has_active_nvidia =
            drm_status == ProbeStatus::Done && drm.nvidia_cards > drm.asleep_nvidia_cards;
        let (nvidia_gpus, nvidia_status) = if !has_active_nvidia {
            (Vec::new(), ProbeStatus::Done)
        } else {
            match run_probe_command_guarded_outcome(
                &slots.nvidia_gpu,
                nvidia_cmd,
                timeout,
                PROBE_CAPTURE_LIMIT,
            )
            .await
            {
                ProbeOutcome::Done(Some(text)) => (parse_nvidia_gpus(&text), ProbeStatus::Done),
                ProbeOutcome::Done(None) => (Vec::new(), ProbeStatus::Done),
                ProbeOutcome::Busy => (Vec::new(), ProbeStatus::Busy),
                ProbeOutcome::TimedOut => (Vec::new(), ProbeStatus::TimedOut),
            }
        };
        classify_linux_gpus(nvidia_gpus, nvidia_status, drm, drm_status)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (sys_root, nvidia_cmd);
        match run_probe_command_guarded_outcome(
            &slots.macos_gpu,
            macos_gpu_cmd,
            timeout,
            IOREG_CAPTURE_LIMIT,
        )
        .await
        {
            ProbeOutcome::Done(Some(text)) => (parse_macos_ioreg_gpus(&text), Vec::new()),
            ProbeOutcome::Done(None) => (Vec::new(), Vec::new()),
            ProbeOutcome::Busy => (
                Vec::new(),
                vec![Unreported {
                    part: UnreportedPart::GpuLoad,
                    reason: UnreportedReason::Busy,
                }],
            ),
            ProbeOutcome::TimedOut => (
                Vec::new(),
                vec![Unreported {
                    part: UnreportedPart::GpuLoad,
                    reason: UnreportedReason::TimedOut,
                }],
            ),
        }
    }
    #[cfg(windows)]
    {
        let _ = (sys_root, macos_gpu_cmd);
        let (nvidia, adapters) = tokio::join!(
            run_probe_command_guarded_outcome(
                &slots.nvidia_gpu,
                nvidia_cmd,
                timeout,
                PROBE_CAPTURE_LIMIT,
            ),
            run_guarded_probe_outcome(&slots.windows_gpu, "windows-gpus", timeout, || {
                Some(windows::probe::gpus())
            }),
        );
        let (nvidia, nvidia_status) = match nvidia {
            ProbeOutcome::Done(text) => (
                text.map(|text| parse_nvidia_gpus(&text))
                    .unwrap_or_default(),
                ProbeStatus::Done,
            ),
            ProbeOutcome::Busy => (Vec::new(), ProbeStatus::Busy),
            ProbeOutcome::TimedOut => (Vec::new(), ProbeStatus::TimedOut),
        };
        let (adapters, adapters_status) = match adapters {
            ProbeOutcome::Done(gpus) => (gpus.unwrap_or_default(), ProbeStatus::Done),
            ProbeOutcome::Busy => (Vec::new(), ProbeStatus::Busy),
            ProbeOutcome::TimedOut => (Vec::new(), ProbeStatus::TimedOut),
        };
        classify_windows_gpus(nvidia, nvidia_status, adapters, adapters_status)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (sys_root, nvidia_cmd, macos_gpu_cmd, timeout, slots);
        (Vec::new(), Vec::new())
    }
}

/// Combines Linux `nvidia-smi` and DRM probe results and derives honest `unreported` entries.
pub fn classify_linux_gpus(
    nvidia_gpus: Vec<Gpu>,
    nvidia_status: ProbeStatus,
    drm: LinuxDrmReport,
    drm_status: ProbeStatus,
) -> (Vec<Gpu>, Vec<Unreported>) {
    let mut unrep = Vec::new();
    let nvidia_count = nvidia_gpus.len();
    let nvidia_empty = nvidia_count == 0;
    let active_nvidia_cards = drm.nvidia_cards.saturating_sub(drm.asleep_nvidia_cards);
    let uncovered_asleep_nvidia = if nvidia_count >= drm.nvidia_cards {
        0
    } else {
        drm.asleep_nvidia_cards
            .min(drm.nvidia_cards.saturating_sub(nvidia_count))
    };
    let uncovered_asleep = drm
        .asleep_other_cards
        .saturating_add(uncovered_asleep_nvidia);
    let merged = merge_gpus(nvidia_gpus, drm.gpus);

    match drm_status {
        ProbeStatus::TimedOut => push_unreported_unique(
            &mut unrep,
            [Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::TimedOut,
            }],
        ),
        ProbeStatus::Busy => push_unreported_unique(
            &mut unrep,
            [Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Busy,
            }],
        ),
        ProbeStatus::Done => {}
    }

    if nvidia_empty && active_nvidia_cards > 0 {
        let reason = match nvidia_status {
            ProbeStatus::TimedOut => UnreportedReason::TimedOut,
            ProbeStatus::Busy => UnreportedReason::Busy,
            ProbeStatus::Done => UnreportedReason::NeedsVendorTool,
        };
        push_unreported_unique(
            &mut unrep,
            [Unreported {
                part: UnreportedPart::GpuLoad,
                reason,
            }],
        );
    } else if nvidia_empty && nvidia_status == ProbeStatus::TimedOut {
        push_unreported_unique(
            &mut unrep,
            [Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::TimedOut,
            }],
        );
    } else if nvidia_empty && nvidia_status == ProbeStatus::Busy {
        push_unreported_unique(
            &mut unrep,
            [Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Busy,
            }],
        );
    }

    if uncovered_asleep > 0 {
        push_unreported_unique(
            &mut unrep,
            [Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Asleep,
            }],
        );
    }
    if drm.intel_without_busy && !merged.iter().any(|g| g.utilization_pct.is_some()) {
        push_unreported_unique(
            &mut unrep,
            [Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::NoSensor,
            }],
        );
    }

    (merged, unrep)
}

/// Returns the static `unreported` entries for an operating system whose public API does not
/// expose processor temperature or system fans (macOS with Q1=no, Windows).
pub fn static_unreported_for_os(os: &str, parts: ProbeParts) -> Vec<Unreported> {
    let mut out = Vec::new();
    if matches!(os, "macos" | "windows") {
        if parts.cpu {
            out.push(Unreported {
                part: UnreportedPart::CpuTemperature,
                reason: UnreportedReason::NotExposed,
            });
        }
        if parts.sensors {
            out.push(Unreported {
                part: UnreportedPart::Fans,
                reason: UnreportedReason::NotExposed,
            });
        }
    }
    out
}

async fn probe_sensors_for_os(
    sys_root: PathBuf,
    timeout: Duration,
    slots: &ProbeSlots,
) -> (Sensors, Vec<Unreported>) {
    #[cfg(target_os = "linux")]
    {
        match run_guarded_probe_outcome(&slots.sensors, "sensors", timeout, move || {
            Some(read_linux_sensors(&sys_root))
        })
        .await
        {
            ProbeOutcome::Done(Some(sensors)) => {
                let mut unrep = Vec::new();
                if sensors.fans.is_empty() {
                    unrep.push(Unreported {
                        part: UnreportedPart::Fans,
                        reason: UnreportedReason::NoSensor,
                    });
                }
                (sensors, unrep)
            }
            ProbeOutcome::Done(None) => (
                Sensors::default(),
                vec![Unreported {
                    part: UnreportedPart::Fans,
                    reason: UnreportedReason::NoSensor,
                }],
            ),
            ProbeOutcome::Busy => (
                Sensors::default(),
                vec![Unreported {
                    part: UnreportedPart::Fans,
                    reason: UnreportedReason::Busy,
                }],
            ),
            ProbeOutcome::TimedOut => (
                Sensors::default(),
                vec![Unreported {
                    part: UnreportedPart::Fans,
                    reason: UnreportedReason::TimedOut,
                }],
            ),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sys_root, timeout, slots);
        (
            Sensors::default(),
            vec![Unreported {
                part: UnreportedPart::Fans,
                reason: UnreportedReason::NotExposed,
            }],
        )
    }
}

/// Single-flight guard for one kind of hardware probe.
///
/// At most one probe of a kind may run at once. If a second caller arrives while an in-flight read
/// is still within its timeout, it returns [`ProbeOutcome::Busy`] immediately without spawning
/// another thread or subprocess. If a read exceeds its timeout, the slot is marked timed out so
/// later polls report [`ProbeOutcome::TimedOut`] until the slow read finally returns and clears
/// the slot automatically.
#[derive(Clone, Debug, Default)]
pub struct ProbeSlot {
    in_flight: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
}

impl ProbeSlot {
    /// Create a fresh, idle probe slot.
    pub fn new() -> Self {
        Self {
            in_flight: Arc::new(AtomicBool::new(false)),
            timed_out: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Return `true` when a read is currently in flight or stuck on this slot.
    pub fn is_busy(&self) -> bool {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Return `true` when the currently in-flight read on this slot has exceeded its timeout.
    pub fn is_timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }

    fn mark_timed_out(&self) {
        self.timed_out.store(true, Ordering::Release);
    }

    fn try_acquire(&self) -> Option<ProbeSlotGuard> {
        self.in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| {
                self.timed_out.store(false, Ordering::Release);
                ProbeSlotGuard {
                    in_flight: Arc::clone(&self.in_flight),
                    timed_out: Arc::clone(&self.timed_out),
                }
            })
    }
}

struct ProbeSlotGuard {
    in_flight: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
}

impl Drop for ProbeSlotGuard {
    fn drop(&mut self) {
        self.timed_out.store(false, Ordering::Release);
        self.in_flight.store(false, Ordering::Release);
    }
}

#[cfg(target_os = "linux")]
static CPU_TEMP_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(target_os = "linux")]
static DRM_GPUS_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(target_os = "linux")]
static DRM_AWAKE_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(target_os = "linux")]
static SENSORS_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(any(target_os = "linux", windows))]
static NVIDIA_GPU_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(any(target_os = "linux", windows))]
static NVIDIA_PMON_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(target_os = "macos")]
static MACOS_GPU_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(windows)]
static WINDOWS_GPU_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(windows)]
static WINDOWS_GPU_PROCS_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);
#[cfg(any(target_os = "linux", windows))]
static BATTERY_SLOT: LazyLock<ProbeSlot> = LazyLock::new(ProbeSlot::new);

/// Probe per-process graphics memory (in bytes) via one `nvidia-smi` invocation bounded by
/// `timeout`.
pub async fn probe_gpu_process_memory(cmd: CommandSpec, timeout: Duration) -> HashMap<u32, u64> {
    run_probe_command(cmd, timeout)
        .await
        .as_deref()
        .map(parse_nvidia_pmon_procs)
        .unwrap_or_default()
}

/// Probe per-process graphics memory (in bytes) with OS-aware single-flight guards.
///
/// On Linux, reads `/sys/class/drm` first and skips `nvidia-smi pmon` whenever DRM is busy/timed
/// out, has no NVIDIA cards, or every NVIDIA card is runtime-suspended, so polling `sys.procs`
/// never wakes a sleeping dGPU on a hybrid laptop. On macOS returns an empty map immediately.
pub async fn probe_gpu_process_memory_for_os(
    sys_root: PathBuf,
    cmd: CommandSpec,
    timeout: Duration,
) -> HashMap<u32, u64> {
    probe_gpu_process_memory_with_slots(sys_root, cmd, timeout, &ProbeSlots::global()).await
}

async fn probe_gpu_process_memory_with_slots(
    sys_root: PathBuf,
    cmd: CommandSpec,
    timeout: Duration,
    slots: &ProbeSlots,
) -> HashMap<u32, u64> {
    #[cfg(target_os = "linux")]
    {
        let drm_outcome =
            run_guarded_probe_outcome(&slots.drm_awake, "drm-awake", timeout, move || {
                Some(read_linux_drm_report(&sys_root))
            })
            .await;
        let has_active_nvidia = matches!(
            drm_outcome,
            ProbeOutcome::Done(Some(ref r)) if r.nvidia_cards > r.asleep_nvidia_cards
        );
        if !has_active_nvidia {
            return HashMap::new();
        }
        match run_probe_command_guarded_outcome(
            &slots.nvidia_pmon,
            cmd,
            timeout,
            PROBE_CAPTURE_LIMIT,
        )
        .await
        {
            ProbeOutcome::Done(Some(text)) => parse_nvidia_pmon_procs(&text),
            _ => HashMap::new(),
        }
    }
    #[cfg(windows)]
    {
        let _ = sys_root;
        // Windows counts this for every vendor. `nvidia-smi pmon` knows it only for cards that no
        // desktop runs on, so it is asked where Windows has no such counter.
        if let ProbeOutcome::Done(Some(counted)) = run_guarded_probe_outcome(
            &slots.windows_gpu_procs,
            "windows-gpu-procs",
            timeout,
            windows::probe::process_memory,
        )
        .await
        {
            return parse_windows_gpu_process_memory(&counted);
        }
        match run_probe_command_guarded_outcome(
            &slots.nvidia_pmon,
            cmd,
            timeout,
            PROBE_CAPTURE_LIMIT,
        )
        .await
        {
            ProbeOutcome::Done(Some(text)) => parse_nvidia_pmon_procs(&text),
            _ => HashMap::new(),
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (sys_root, cmd, timeout, slots);
        HashMap::new()
    }
}

/// Merge GPU lists from `nvidia-smi` and `/sys/class/drm`, avoiding duplicate NVIDIA cards when
/// `nvidia-smi` already reported them.
pub fn merge_gpus(nvidia: Vec<Gpu>, drm: Vec<Gpu>) -> Vec<Gpu> {
    let has_nvidia = !nvidia.is_empty();
    let mut out = nvidia;
    for gpu in drm {
        if has_nvidia && gpu.vendor.as_deref() == Some("nvidia") {
            continue;
        }
        out.push(gpu);
    }
    out
}

/// Run a blocking probe on a dedicated detached thread (outside the Tokio blocking pool) guarded
/// by `slot`, with a wall-clock `timeout`, distinguishing completion, busy slot, and timeout.
pub async fn run_guarded_probe_outcome<T, F>(
    slot: &ProbeSlot,
    name: &'static str,
    timeout: Duration,
    work: F,
) -> ProbeOutcome<Option<T>>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    let Some(guard) = slot.try_acquire() else {
        return if slot.is_timed_out() {
            ProbeOutcome::TimedOut
        } else {
            ProbeOutcome::Busy
        };
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Keep the thread name within Linux's 15-byte `TASK_COMM_LEN - 1` limit so
    // `pthread_setname_np` sets `/proc/self/task/<tid>/comm` reliably.
    let mut thread_name = format!("probe-{name}");
    if thread_name.len() > 15 {
        let mut end = 15;
        while !thread_name.is_char_boundary(end) {
            end -= 1;
        }
        thread_name.truncate(end);
    }
    let spawned = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let value = work();
            // Free the slot before answering, so a caller that sees the answer can start the
            // next read on this slot at once.
            drop(guard);
            let _ = tx.send(value);
        });
    if spawned.is_err() {
        return ProbeOutcome::Done(None);
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(value)) => ProbeOutcome::Done(value),
        Ok(Err(_)) => ProbeOutcome::Done(None),
        Err(_) => {
            slot.mark_timed_out();
            ProbeOutcome::TimedOut
        }
    }
}

/// Run a blocking probe on a dedicated detached thread (outside the Tokio blocking pool) guarded
/// by `slot`, with a wall-clock `timeout`.
///
/// If `slot` already has a read in flight (for example a stuck driver read), this returns `None`
/// immediately without spawning another thread. Because the thread is detached, a wedged kernel
/// read never blocks Tokio's blocking pool or process exit.
pub async fn run_guarded_probe<T, F>(
    slot: &ProbeSlot,
    name: &'static str,
    timeout: Duration,
    work: F,
) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    match run_guarded_probe_outcome(slot, name, timeout, work).await {
        ProbeOutcome::Done(value) => value,
        ProbeOutcome::Busy | ProbeOutcome::TimedOut => None,
    }
}

/// Run a one-off blocking probe on a dedicated detached thread with a wall-clock timeout,
/// returning `None` if it panics or exceeds `timeout`.
pub async fn run_blocking_probe<T, F>(timeout: Duration, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    let slot = ProbeSlot::new();
    run_guarded_probe(&slot, "oneshot", timeout, work).await
}

/// Probe CPU package temperature from `sys_root` on Linux; absent on macOS and Windows.
pub async fn probe_cpu_temperature(sys_root: PathBuf, timeout: Duration) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        run_guarded_probe(&CPU_TEMP_SLOT, "cpu-temp", timeout, move || {
            read_linux_cpu_temperature(&sys_root)
        })
        .await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sys_root, timeout);
        None
    }
}

/// Probe NVIDIA GPUs by running `cmd` with a bounded timeout.
pub async fn probe_nvidia_gpus(cmd: CommandSpec, timeout: Duration) -> Vec<Gpu> {
    run_probe_command(cmd, timeout)
        .await
        .map(|text| parse_nvidia_gpus(&text))
        .unwrap_or_default()
}

/// Probe macOS GPUs by running `cmd` (normally `/usr/sbin/ioreg -r -d 1 -w 0 -c IOAccelerator`)
/// with a bounded timeout and a 512 KiB capture limit.
pub async fn probe_macos_gpus(cmd: CommandSpec, timeout: Duration) -> Vec<Gpu> {
    match run_probe_command_outcome_with_limit(cmd, timeout, IOREG_CAPTURE_LIMIT).await {
        ProbeOutcome::Done(Some(text)) => parse_macos_ioreg_gpus(&text),
        _ => Vec::new(),
    }
}

/// Probe graphics cards exposed under Linux `<sys_root>/class/drm`; empty on macOS and Windows.
pub async fn probe_drm_gpus(sys_root: PathBuf, timeout: Duration) -> Vec<Gpu> {
    #[cfg(target_os = "linux")]
    {
        run_guarded_probe(&DRM_GPUS_SLOT, "drm-gpus", timeout, move || {
            Some(read_linux_drm_gpus(&sys_root))
        })
        .await
        .unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sys_root, timeout);
        Vec::new()
    }
}

/// Probe non-CPU, non-GPU temperatures and system fans under Linux `<sys_root>/class/hwmon`.
pub async fn probe_linux_sensors(sys_root: PathBuf, timeout: Duration) -> Sensors {
    #[cfg(target_os = "linux")]
    {
        run_guarded_probe(&SENSORS_SLOT, "sensors", timeout, move || {
            Some(read_linux_sensors(&sys_root))
        })
        .await
        .unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sys_root, timeout);
        Sensors::default()
    }
}

/// Probe the macOS system battery by running `cmd` (normally `/usr/bin/pmset -g batt`) within
/// `timeout` and parsing its output.
pub async fn probe_macos_battery(cmd: CommandSpec, timeout: Duration) -> Option<Battery> {
    let text = run_probe_command(cmd, timeout).await?;
    parse_macos_pmset_batt(&text)
}

/// Probe the system battery using the platform's own interface, bounded by `timeout`.
pub async fn probe_battery(
    sys_root: PathBuf,
    macos_cmd: CommandSpec,
    timeout: Duration,
) -> Option<Battery> {
    probe_battery_with_slot(sys_root, macos_cmd, timeout, &ProbeSlots::global()).await
}

async fn probe_battery_with_slot(
    sys_root: PathBuf,
    macos_cmd: CommandSpec,
    timeout: Duration,
    slots: &ProbeSlots,
) -> Option<Battery> {
    #[cfg(target_os = "linux")]
    {
        let _ = macos_cmd;
        run_guarded_probe(&slots.battery, "battery", timeout, move || {
            read_linux_battery(&sys_root)
        })
        .await
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (sys_root, slots);
        probe_macos_battery(macos_cmd, timeout).await
    }
    #[cfg(windows)]
    {
        let _ = (sys_root, macos_cmd);
        run_guarded_probe(&slots.battery, "battery", timeout, || {
            let raw = crate::win_proc::query_system_power_status()?;
            parse_windows_power_status(
                raw.ac_line_status,
                raw.battery_flag,
                raw.battery_life_percent,
                raw.battery_life_time,
            )
        })
        .await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (sys_root, macos_cmd, timeout, slots);
        None
    }
}

async fn run_probe_command_outcome_with_limit(
    command: CommandSpec,
    timeout: Duration,
    capture_limit: usize,
) -> ProbeOutcome<Option<String>> {
    let options = RunOptions::new(command)
        .c_locale()
        .timeout(timeout)
        .kill_grace(PROBE_KILL_GRACE)
        .capture_limit(capture_limit);
    match run(options).await {
        Ok(output) if output.timed_out => ProbeOutcome::TimedOut,
        Ok(output) if output.success() => ProbeOutcome::Done(Some(output.stdout.text)),
        _ => ProbeOutcome::Done(None),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn hold_slot_until_exit<F>(slot: &ProbeSlot, guard: ProbeSlotGuard, waiter: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    slot.mark_timed_out();
    tokio::spawn(async move {
        let _guard = guard;
        waiter.await;
    });
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn run_probe_command_guarded_outcome(
    slot: &ProbeSlot,
    command: CommandSpec,
    timeout: Duration,
    capture_limit: usize,
) -> ProbeOutcome<Option<String>> {
    let Some(guard) = slot.try_acquire() else {
        return if slot.is_timed_out() {
            ProbeOutcome::TimedOut
        } else {
            ProbeOutcome::Busy
        };
    };
    let options = RunOptions::new(command)
        .c_locale()
        .timeout(timeout)
        .kill_grace(PROBE_KILL_GRACE)
        .capture_limit(capture_limit);
    match run_with_survivor(options).await {
        Ok((_output, Some(mut surviving_child))) => {
            // The child did not exit within `terminate_tree`'s post-kill wait (for example it is
            // stuck in kernel uninterruptible sleep `D` state). Keep the slot marked busy and
            // timed out until `wait()` actually reaps the child so subsequent polls return
            // `TimedOut` immediately instead of piling up more stuck processes.
            hold_slot_until_exit(slot, guard, async move {
                let _ = surviving_child.inner_mut().wait().await;
            });
            ProbeOutcome::TimedOut
        }
        Ok((output, None)) if output.timed_out => ProbeOutcome::TimedOut,
        Ok((output, None)) if output.success() => ProbeOutcome::Done(Some(output.stdout.text)),
        _ => ProbeOutcome::Done(None),
    }
}

async fn run_probe_command(command: CommandSpec, timeout: Duration) -> Option<String> {
    match run_probe_command_outcome_with_limit(command, timeout, PROBE_CAPTURE_LIMIT).await {
        ProbeOutcome::Done(text) => text,
        ProbeOutcome::Busy | ProbeOutcome::TimedOut => None,
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::path::Path;
    #[cfg(unix)]
    use std::time::Instant;

    use super::*;

    #[cfg(target_os = "linux")]
    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn linux_gpu_classification_reports_asleep_needs_vendor_tool_no_sensor_busy_and_timeout() {
        // Suspended non-NVIDIA card reports asleep.
        let asleep_drm = LinuxDrmReport {
            gpus: vec![Gpu {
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
            }],
            asleep_cards: 1,
            nvidia_cards: 0,
            asleep_nvidia_cards: 0,
            asleep_other_cards: 1,
            intel_without_busy: false,
            has_nvidia_card: false,
        };
        let (_, unrep) =
            classify_linux_gpus(Vec::new(), ProbeStatus::Done, asleep_drm, ProbeStatus::Done);
        assert_eq!(
            unrep,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Asleep,
            }]
        );

        // Suspended NVIDIA card where nvidia-smi was skipped reports ONLY asleep, never
        // needs_vendor_tool.
        let asleep_nv_drm = LinuxDrmReport {
            gpus: vec![Gpu {
                id: "drm:card1".to_owned(),
                name: "NVIDIA GPU".to_owned(),
                vendor: Some("nvidia".to_owned()),
                memory_total: None,
                memory_used: None,
                memory_shared: false,
                utilization_pct: None,
                temperature_c: None,
                power_w: None,
                fan_pct: None,
                fan_rpm: None,
            }],
            asleep_cards: 1,
            nvidia_cards: 1,
            asleep_nvidia_cards: 1,
            asleep_other_cards: 0,
            intel_without_busy: false,
            has_nvidia_card: true,
        };
        let (_, unrep) = classify_linux_gpus(
            Vec::new(),
            ProbeStatus::Done,
            asleep_nv_drm.clone(),
            ProbeStatus::Done,
        );
        assert_eq!(
            unrep,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Asleep,
            }]
        );

        // If nvidia-smi already reported live figures for the NVIDIA card, never also report
        // asleep for that same card.
        let live_nv = vec![Gpu {
            id: "nvidia:0".to_owned(),
            name: "NVIDIA GeForce RTX 4070".to_owned(),
            vendor: Some("nvidia".to_owned()),
            memory_total: Some(12 * 1024 * MIB),
            memory_used: Some(1024 * MIB),
            memory_shared: false,
            utilization_pct: Some(15.0),
            temperature_c: Some(45.0),
            power_w: Some(35.0),
            fan_pct: Some(30.0),
            fan_rpm: None,
        }];
        let (merged, unrep) =
            classify_linux_gpus(live_nv, ProbeStatus::Done, asleep_nv_drm, ProbeStatus::Done);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "nvidia:0");
        assert!(
            unrep.is_empty(),
            "unexpected contradictory asleep: {unrep:?}"
        );

        // Active DRM NVIDIA card without nvidia-smi reports needs_vendor_tool.
        let nv_drm = LinuxDrmReport {
            gpus: vec![Gpu {
                id: "drm:card0".to_owned(),
                name: "NVIDIA GPU".to_owned(),
                vendor: Some("nvidia".to_owned()),
                memory_total: None,
                memory_used: None,
                memory_shared: false,
                utilization_pct: None,
                temperature_c: None,
                power_w: None,
                fan_pct: None,
                fan_rpm: None,
            }],
            asleep_cards: 0,
            nvidia_cards: 1,
            asleep_nvidia_cards: 0,
            asleep_other_cards: 0,
            intel_without_busy: false,
            has_nvidia_card: true,
        };
        let (gpus, unrep) = classify_linux_gpus(
            Vec::new(),
            ProbeStatus::Done,
            nv_drm.clone(),
            ProbeStatus::Done,
        );
        assert_eq!(gpus.len(), 1);
        assert_eq!(
            unrep,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::NeedsVendorTool,
            }]
        );

        // Same DRM NVIDIA card when nvidia-smi timed out reports timed_out; when busy reports busy.
        let (_, unrep) = classify_linux_gpus(
            Vec::new(),
            ProbeStatus::TimedOut,
            nv_drm.clone(),
            ProbeStatus::Done,
        );
        assert_eq!(
            unrep,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::TimedOut,
            }]
        );
        let (_, unrep) =
            classify_linux_gpus(Vec::new(), ProbeStatus::Busy, nv_drm, ProbeStatus::Done);
        assert_eq!(
            unrep,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Busy,
            }]
        );

        // Intel card without busy file reports no_sensor.
        let intel_drm = LinuxDrmReport {
            gpus: vec![Gpu {
                id: "drm:card0".to_owned(),
                name: "Intel GPU".to_owned(),
                vendor: Some("intel".to_owned()),
                memory_total: None,
                memory_used: None,
                memory_shared: true,
                utilization_pct: None,
                temperature_c: None,
                power_w: None,
                fan_pct: None,
                fan_rpm: None,
            }],
            asleep_cards: 0,
            nvidia_cards: 0,
            asleep_nvidia_cards: 0,
            asleep_other_cards: 0,
            intel_without_busy: true,
            has_nvidia_card: false,
        };
        let (_, unrep) =
            classify_linux_gpus(Vec::new(), ProbeStatus::Done, intel_drm, ProbeStatus::Done);
        assert_eq!(
            unrep,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::NoSensor,
            }]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hybrid_laptop_skips_nvidia_smi_when_nvidia_drm_card_is_suspended() {
        let dir = tempfile::tempdir().unwrap();
        // Active Intel iGPU on root PCI bus.
        write(dir.path(), "class/drm/card0/device/vendor", "0x8086\n");
        write(
            dir.path(),
            "class/drm/card0/device/uevent",
            "DRIVER=i915\nPCI_SLOT_NAME=0000:00:02.0\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/power/runtime_status",
            "active\n",
        );
        write(
            dir.path(),
            "class/drm/card0/device/gpu_busy_percent",
            "12\n",
        );
        // Sleeping NVIDIA dGPU.
        write(dir.path(), "class/drm/card1/device/vendor", "0x10de\n");
        write(
            dir.path(),
            "class/drm/card1/device/power/runtime_status",
            "suspended\n",
        );

        let counter = dir.path().join("nvidia-smi-called.log");
        let nvidia_cmd = CommandSpec::argv(
            "sh",
            [
                "-c",
                &format!(
                    "echo woke >> '{}' && printf '0, NVIDIA GeForce RTX 4060, 8192, 0, 0, 40, 5, 0\\n'",
                    counter.display()
                ),
            ],
        );

        let snap = probe_selected_with_slots(
            ProbeConfig {
                sys_root: dir.path().to_path_buf(),
                nvidia_gpu_cmd: nvidia_cmd,
                macos_gpu_cmd: CommandSpec::argv("sh", ["-c", "exit 1"]),
                macos_battery_cmd: CommandSpec::argv("sh", ["-c", "exit 1"]),
                timeout: Duration::from_secs(60),
            },
            ProbeParts {
                gpus: true,
                ..ProbeParts::default()
            },
            ProbeSlots::isolated(),
        )
        .await;

        assert!(
            !counter.exists(),
            "nvidia-smi must not run when every NVIDIA DRM card is runtime-suspended"
        );
        assert_eq!(snap.gpus.len(), 2);
        assert_eq!(snap.gpus[0].vendor.as_deref(), Some("intel"));
        assert!(snap.gpus[0].memory_shared);
        assert_eq!(snap.gpus[1].vendor.as_deref(), Some("nvidia"));
        assert_eq!(snap.gpus[1].utilization_pct, None);
        assert_eq!(
            snap.unreported,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Asleep,
            }]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn busy_drm_slot_never_runs_nvidia_smi_on_hybrid_laptop() {
        let dir = tempfile::tempdir().unwrap();
        // Suspended NVIDIA dGPU under DRM.
        write(dir.path(), "class/drm/card1/device/vendor", "0x10de\n");
        write(
            dir.path(),
            "class/drm/card1/device/power/runtime_status",
            "suspended\n",
        );

        let counter = dir.path().join("nvidia-smi-busy.log");
        let nvidia_cmd = CommandSpec::argv(
            "sh",
            [
                "-c",
                &format!(
                    "echo woke >> '{}' && printf '0, NVIDIA GeForce RTX 4060, 8192, 0, 0, 40, 5, 0\\n'",
                    counter.display()
                ),
            ],
        );

        let slots = ProbeSlots::isolated();
        let held = slots.drm_gpus.try_acquire().expect("drm slot must be free");
        let snap = probe_selected_with_slots(
            ProbeConfig {
                sys_root: dir.path().to_path_buf(),
                nvidia_gpu_cmd: nvidia_cmd,
                macos_gpu_cmd: CommandSpec::argv("sh", ["-c", "exit 1"]),
                macos_battery_cmd: CommandSpec::argv("sh", ["-c", "exit 1"]),
                timeout: Duration::from_secs(60),
            },
            ProbeParts {
                gpus: true,
                ..ProbeParts::default()
            },
            slots.clone(),
        )
        .await;
        drop(held);

        assert!(
            !counter.exists(),
            "nvidia-smi must not run when the DRM probe slot is busy"
        );
        assert!(snap.gpus.is_empty());
        assert_eq!(
            snap.unreported,
            vec![Unreported {
                part: UnreportedPart::GpuLoad,
                reason: UnreportedReason::Busy,
            }]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_pmon_skips_when_nvidia_suspended_absent_or_drm_busy_and_runs_when_active() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("pmon-calls.log");
        let pmon_cmd = CommandSpec::argv(
            "sh",
            [
                "-c",
                &format!(
                    "echo call >> '{}' && printf '# gpu pid type fb ccpm command\\n0 4242 C+G 512 - python3\\n'",
                    counter.display()
                ),
            ],
        );
        let slots = ProbeSlots::isolated();

        // 1. No NVIDIA card under DRM -> skip pmon.
        let empty = probe_gpu_process_memory_with_slots(
            dir.path().to_path_buf(),
            pmon_cmd.clone(),
            Duration::from_secs(60),
            &slots,
        )
        .await;
        assert!(empty.is_empty());
        assert!(
            !counter.exists(),
            "pmon must not run without an NVIDIA card"
        );

        // 2. Suspended NVIDIA card -> skip pmon.
        write(dir.path(), "class/drm/card1/device/vendor", "0x10de\n");
        write(
            dir.path(),
            "class/drm/card1/device/power/runtime_status",
            "suspended\n",
        );
        let asleep = probe_gpu_process_memory_with_slots(
            dir.path().to_path_buf(),
            pmon_cmd.clone(),
            Duration::from_secs(60),
            &slots,
        )
        .await;
        assert!(asleep.is_empty());
        assert!(!counter.exists(), "pmon must not wake a suspended dGPU");

        // 3. Active NVIDIA card, but another read of it in flight (busy) -> skip pmon.
        write(
            dir.path(),
            "class/drm/card1/device/power/runtime_status",
            "active\n",
        );
        let held = slots.drm_awake.try_acquire().unwrap();
        let busy = probe_gpu_process_memory_with_slots(
            dir.path().to_path_buf(),
            pmon_cmd.clone(),
            Duration::from_secs(60),
            &slots,
        )
        .await;
        drop(held);
        assert!(busy.is_empty());
        assert!(!counter.exists(), "pmon must not run when DRM slot is busy");

        // 4. Active NVIDIA card, also while sys.info reads the cards -> runs pmon once.
        let held = slots.drm_gpus.try_acquire().unwrap();
        let active = probe_gpu_process_memory_with_slots(
            dir.path().to_path_buf(),
            pmon_cmd,
            Duration::from_secs(60),
            &slots,
        )
        .await;
        drop(held);
        assert_eq!(active.get(&4242), Some(&(512 * MIB)));
        assert_eq!(fs::read_to_string(&counter).unwrap().lines().count(), 1);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[tokio::test]
    async fn surviving_command_keeps_probe_slot_timed_out_until_exit() {
        let slot = ProbeSlot::new();
        let guard = slot.try_acquire().unwrap();
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<()>();

        hold_slot_until_exit(&slot, guard, async move {
            let _ = exit_rx.await;
        });

        // While the surviving child has not exited, the slot stays marked busy + timed_out and
        // later command probes immediately return TimedOut without spawning anything.
        assert!(slot.is_busy());
        assert!(slot.is_timed_out());
        let blocked = run_probe_command_guarded_outcome(
            &slot,
            CommandSpec::argv("legion-must-not-spawn", Vec::<&str>::new()),
            Duration::from_secs(60),
            PROBE_CAPTURE_LIMIT,
        )
        .await;
        assert_eq!(blocked, ProbeOutcome::TimedOut);

        // Once the child exits, both flags clear automatically.
        let _ = exit_tx.send(());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while slot.is_busy() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!slot.is_busy());
        assert!(!slot.is_timed_out());
    }

    #[tokio::test]
    async fn busy_probe_slot_reports_busy_not_timed_out_until_timeout_expires() {
        let slot = ProbeSlot::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let slot_bg = slot.clone();
        let first = tokio::spawn(async move {
            run_guarded_probe_outcome(&slot_bg, "busy-test", Duration::from_secs(60), move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(60));
                Some(7u32)
            })
            .await
        });

        tokio::time::timeout(Duration::from_secs(60), started_rx)
            .await
            .expect("first probe did not start")
            .expect("started_tx dropped");

        // Overlapping call while first probe is still within its timeout must get Busy, not TimedOut.
        let second =
            run_guarded_probe_outcome(&slot, "busy-test", Duration::from_secs(60), || Some(8u32))
                .await;
        assert_eq!(second, ProbeOutcome::Busy);

        let _ = release_tx.send(());
        assert_eq!(first.await.unwrap(), ProbeOutcome::Done(Some(7)));

        // Once a probe actually exceeds its timeout, subsequent calls see TimedOut until it clears.
        let (stuck_release_tx, stuck_release_rx) = std::sync::mpsc::channel::<()>();
        let timed_out =
            run_guarded_probe_outcome(&slot, "busy-test", Duration::from_millis(50), move || {
                let _ = stuck_release_rx.recv_timeout(Duration::from_secs(60));
                Some(9u32)
            })
            .await;
        assert_eq!(timed_out, ProbeOutcome::TimedOut);
        let while_stuck =
            run_guarded_probe_outcome(&slot, "busy-test", Duration::from_millis(50), || {
                Some(10u32)
            })
            .await;
        assert_eq!(while_stuck, ProbeOutcome::TimedOut);
        let _ = stuck_release_tx.send(());
    }

    #[test]
    fn windows_and_macos_unreported_helpers_respect_requested_parts() {
        for os in ["windows", "macos"] {
            let all = static_unreported_for_os(os, ProbeParts::all());
            assert_eq!(
                all,
                vec![
                    Unreported {
                        part: UnreportedPart::CpuTemperature,
                        reason: UnreportedReason::NotExposed,
                    },
                    Unreported {
                        part: UnreportedPart::Fans,
                        reason: UnreportedReason::NotExposed,
                    },
                ]
            );
            let cpu_only = static_unreported_for_os(
                os,
                ProbeParts {
                    cpu: true,
                    ..ProbeParts::default()
                },
            );
            assert_eq!(
                cpu_only,
                vec![Unreported {
                    part: UnreportedPart::CpuTemperature,
                    reason: UnreportedReason::NotExposed,
                }]
            );
            let none = static_unreported_for_os(os, ProbeParts::default());
            assert!(none.is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_gpu_process_memory_runs_command_once() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("calls.log");
        let script = format!(
            "echo call >> '{}' && printf '# gpu pid type fb ccpm command\\n0 4242 C+G 1024 - python3\\n'",
            counter.display()
        );
        let map = probe_gpu_process_memory(
            CommandSpec::argv("sh", ["-c", &script]),
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(map.get(&4242), Some(&(1024 * MIB)));
        let lines = fs::read_to_string(&counter).unwrap();
        assert_eq!(lines.lines().count(), 1, "expected exactly one invocation");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_selected_only_runs_asked_parts_and_reports_timeout_without_delay() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        write(dir.path(), "class/drm/card0/device/vendor", "0x10de\n");
        let counter = dir.path().join("gpu-calls.log");
        let counting_gpu = CommandSpec::argv(
            "sh",
            [
                "-c",
                &format!("echo hit >> '{}' && exit 1", counter.display()),
            ],
        );

        // Asking only for battery never invokes GPU commands and reports nothing in unreported.
        let snap = probe_selected_with_slots(
            ProbeConfig {
                sys_root: dir.path().to_path_buf(),
                nvidia_gpu_cmd: counting_gpu.clone(),
                macos_gpu_cmd: counting_gpu,
                macos_battery_cmd: CommandSpec::argv("sh", ["-c", "exit 1"]),
                timeout: Duration::from_millis(200),
            },
            ProbeParts {
                battery: true,
                ..ProbeParts::default()
            },
            ProbeSlots::isolated(),
        )
        .await;
        assert!(
            !counter.exists(),
            "gpu command must not run when gpus not asked"
        );
        assert!(snap.unreported.is_empty());

        // A probe command that sleeps past the limit reports timed_out and does not delay reply.
        let started = Instant::now();
        let slow = probe_selected_with_slots(
            ProbeConfig {
                sys_root: dir.path().to_path_buf(),
                nvidia_gpu_cmd: CommandSpec::argv("sh", ["-c", "sleep 30"]),
                macos_gpu_cmd: CommandSpec::argv("sh", ["-c", "sleep 30"]),
                macos_battery_cmd: CommandSpec::argv("sh", ["-c", "exit 1"]),
                timeout: Duration::from_millis(120),
            },
            ProbeParts {
                gpus: true,
                ..ProbeParts::default()
            },
            ProbeSlots::isolated(),
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(25),
            "slow probe delayed reply: {:?}",
            started.elapsed()
        );
        assert!(slow.unreported.contains(&Unreported {
            part: UnreportedPart::GpuLoad,
            reason: UnreportedReason::TimedOut,
        }));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_probe_selected_reports_no_sensor_for_missing_fans() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "class/hwmon/hwmon0/name", "nvme\n");
        write(dir.path(), "class/hwmon/hwmon0/temp1_input", "38000\n");

        let snap = probe_selected_with_slots(
            ProbeConfig {
                sys_root: dir.path().to_path_buf(),
                timeout: Duration::from_secs(60),
                ..ProbeConfig::default()
            },
            ProbeParts {
                sensors: true,
                ..ProbeParts::default()
            },
            ProbeSlots::isolated(),
        )
        .await;
        assert_eq!(snap.sensors.temperatures.len(), 1);
        assert!(snap.sensors.fans.is_empty());
        assert_eq!(
            snap.unreported,
            vec![Unreported {
                part: UnreportedPart::Fans,
                reason: UnreportedReason::NoSensor,
            }]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn fifo_sysfs_and_stuck_slot_keep_thread_count_flat_across_200_calls() {
        use std::ffi::CString;
        use std::sync::atomic::AtomicUsize;

        fn mkfifo_at(path: &Path) {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            let cpath = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `cpath` is a valid NUL-terminated path and mode 0o600 is valid.
            #[allow(unsafe_code)]
            let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed for {}", path.display());
        }

        fn count_threads_named(names: &[&str]) -> usize {
            let Ok(entries) = fs::read_dir("/proc/self/task") else {
                return 0;
            };
            let mut count = 0;
            for entry in entries.flatten() {
                if let Ok(comm) = fs::read_to_string(entry.path().join("comm"))
                    && names.contains(&comm.trim_end_matches('\n'))
                {
                    count += 1;
                }
            }
            count
        }

        let dir = tempfile::tempdir().unwrap();
        mkfifo_at(&dir.path().join("class/hwmon/hwmon0/name"));
        write(dir.path(), "class/power_supply/BAT0/type", "Battery\n");
        mkfifo_at(&dir.path().join("class/power_supply/BAT0/capacity"));
        mkfifo_at(&dir.path().join("class/drm/card0/device/vendor"));

        let missing_cmd =
            CommandSpec::argv("legion-nonexistent-nvidia-smi-probe", Vec::<&str>::new());
        let sysfs_thread_names = [
            "probe-cpu-temp",
            "probe-drm-gpus",
            "probe-sensors",
            "probe-battery",
        ];
        for _ in 0..200 {
            let snap = probe_all(ProbeConfig {
                sys_root: dir.path().to_path_buf(),
                nvidia_gpu_cmd: missing_cmd.clone(),
                macos_gpu_cmd: missing_cmd.clone(),
                macos_battery_cmd: missing_cmd.clone(),
                timeout: Duration::from_millis(200),
            })
            .await;
            assert_eq!(snap.cpu_temperature_c, None);
            assert!(snap.gpus.is_empty());
            assert_eq!(snap.battery, None);
        }
        let drain_deadline = Instant::now() + Duration::from_secs(60);
        while count_threads_named(&sysfs_thread_names) > 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let after_sysfs = count_threads_named(&sysfs_thread_names);
        assert_eq!(
            after_sysfs, 0,
            "FIFO sysfs fixture left {after_sysfs} probe thread(s) alive"
        );

        let stuck_fifo = dir.path().join("stuck.fifo");
        mkfifo_at(&stuck_fifo);
        let slot = ProbeSlot::new();
        let spawned = Arc::new(AtomicUsize::new(0));

        // Only the call that starts the probe waits for it, not the 199 that find it stuck.
        let limit = Duration::from_millis(300);
        let started = Instant::now();
        for _ in 0..200 {
            let fifo_path = stuck_fifo.clone();
            let count = Arc::clone(&spawned);
            let res = run_guarded_probe(&slot, "fifo-test", limit, move || {
                count.fetch_add(1, Ordering::AcqRel);
                fs::read_to_string(&fifo_path).ok()
            })
            .await;
            assert_eq!(res, None);
        }
        let took = started.elapsed();
        // A busy machine may start the thread only after the first call has given up on it.
        let start_deadline = Instant::now() + Duration::from_secs(60);
        while spawned.load(Ordering::Acquire) == 0 && Instant::now() < start_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(spawned.load(Ordering::Acquire), 1);
        assert!(slot.is_busy());
        assert!(took < limit * 100);
        assert_eq!(count_threads_named(&["probe-fifo-test"]), 1);

        fs::write(&stuck_fifo, "unblocked").unwrap();
        let unblock_deadline = Instant::now() + Duration::from_secs(60);
        while (slot.is_busy() || count_threads_named(&["probe-fifo-test"]) > 0)
            && Instant::now() < unblock_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!slot.is_busy());
        assert_eq!(count_threads_named(&["probe-fifo-test"]), 0);
        let ok =
            run_guarded_probe(&slot, "fifo-test", Duration::from_secs(60), || Some(99u32)).await;
        assert_eq!(ok, Some(99));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_macos_battery_runs_command_parses_recorded_output_and_respects_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = dir.path().join("pmset.txt");
        fs::write(
            &fixture,
            "Now drawing from 'Battery Power'\n \
             -InternalBattery-0 (id=4653155)\t73%; discharging; 4:30 remaining present: true\n",
        )
        .unwrap();
        let batt = probe_macos_battery(
            CommandSpec::argv("cat", [fixture.to_string_lossy().as_ref()]),
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(
            batt,
            Some(Battery {
                percent: 73,
                state: BatteryState::Discharging,
                on_ac: Some(false),
                time_left_s: Some(4 * 3600 + 30 * 60),
            })
        );

        let missing = probe_macos_battery(
            CommandSpec::argv("legion-nonexistent-pmset", Vec::<&str>::new()),
            Duration::from_millis(200),
        )
        .await;
        assert_eq!(missing, None);

        let started = Instant::now();
        let slow = probe_macos_battery(
            CommandSpec::argv("sh", ["-c", "sleep 30"]),
            Duration::from_millis(120),
        )
        .await;
        assert_eq!(slow, None);
        assert!(started.elapsed() < Duration::from_secs(25));
    }

    #[tokio::test]
    async fn slow_or_missing_probes_never_fail_or_delay_past_limit() {
        let missing = probe_nvidia_gpus(
            CommandSpec::argv("legion-nonexistent-nvidia-smi-probe", Vec::<&str>::new()),
            Duration::from_millis(200),
        )
        .await;
        assert!(missing.is_empty());

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let probe_finished = Arc::new(AtomicBool::new(false));
        let probe_finished_bg = Arc::clone(&probe_finished);
        let slow = run_blocking_probe(Duration::from_millis(80), move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(60));
            probe_finished_bg.store(true, Ordering::Release);
            Some(42u32)
        })
        .await;
        assert_eq!(slow, None);
        assert!(!probe_finished.load(Ordering::Acquire));
        let _ = release_tx.send(());

        #[cfg(unix)]
        {
            let cmd_started = Instant::now();
            let slow_cmd = probe_nvidia_gpus(
                CommandSpec::argv("sh", ["-c", "sleep 30"]),
                Duration::from_millis(120),
            )
            .await;
            assert!(slow_cmd.is_empty());
            assert!(cmd_started.elapsed() < Duration::from_secs(25));
        }
    }
}
