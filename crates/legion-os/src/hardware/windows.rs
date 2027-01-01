//! Graphics cards of any vendor on Windows, from what Task Manager reads: the graphics kernel for the
//! cards themselves, the `GPU Engine`, `GPU Adapter Memory` and `GPU Process Memory` performance counters
//! for load and memory, and the display driver's own figures for temperature and fan.
//!
//! DXGI would describe the cards too, but its library is not part of every Windows Server, and a
//! node that links it would not start there. The graphics kernel answers through `gdi32.dll`, also
//! for a service nobody is signed in beside.
//!
//! What the counters mean is worked out here by pure functions, so every system tests them; only
//! [`probe`] holds the calls into Windows.

use std::collections::HashMap;

use super::{
    Gpu, MIB, ProbeStatus, Unreported, UnreportedPart, UnreportedReason, merge_gpus,
    push_unreported_unique, round1,
};

/// A card with no more memory of its own than this works in the machine's memory: what firmware sets
/// aside for integrated graphics, where a discrete card of today starts at gigabytes.
const SHARED_MEMORY_CARD: u64 = 512 * MIB;

/// The vendor of the adapters Windows brings itself: the software renderer, Remote Desktop and
/// Hyper-V. None of them is a graphics card.
const VENDOR_MICROSOFT: u32 = 0x1414;

/// `RenderSupported` among the bits of `D3DKMT_ADAPTERTYPE`, which a virtual screen lacks.
const KIND_RENDERS: u32 = 1;
/// `SoftwareDevice` among them.
const KIND_SOFTWARE: u32 = 1 << 2;

/// A graphics adapter as Windows describes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowsAdapter {
    /// Its locally unique id, which also names it in the performance counters. Another one after
    /// each start of the machine.
    pub luid: u64,
    /// Its name, such as `AMD Radeon RX 7800 XT`.
    pub name: String,
    /// Its PCI vendor id.
    pub vendor_id: u32,
    /// The bits of `D3DKMT_ADAPTERTYPE`, where Windows gives them.
    pub kind: Option<u32>,
    /// The memory it has to itself, in bytes.
    pub dedicated_memory: u64,
    /// Its temperature in tenths of a degree, 0 where the driver does not say.
    pub temperature_decicelsius: u32,
    /// The speed of its main fan, 0 where it stands still or the driver does not say.
    pub fan_rpm: u32,
}

/// What the performance counters say about every adapter, by instance name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowsGpuCounters {
    /// `GPU Engine(*)\Utilization Percentage`: one instance per process and engine.
    pub engine_pct: Vec<(String, f64)>,
    /// `GPU Adapter Memory(*)\Dedicated Usage`, in bytes.
    pub dedicated_bytes: Vec<(String, f64)>,
    /// `GPU Adapter Memory(*)\Shared Usage`, in bytes.
    pub shared_bytes: Vec<(String, f64)>,
}

/// What the name of a counter instance says, such as
/// `pid_4321_luid_0x00000000_0x0000D1F4_phys_0_eng_3_engtype_3D`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Instance {
    pid: Option<u32>,
    luid: u64,
    /// The card in a linked group, and its engine.
    engine: (u32, Option<u32>),
}

fn parse_instance(name: &str) -> Option<Instance> {
    let mut parts = name.split('_');
    let mut pid = None;
    let mut luid = None;
    let mut phys = 0;
    let mut engine = None;
    while let Some(key) = parts.next() {
        match key {
            "pid" => pid = Some(parts.next()?.parse().ok()?),
            "luid" => {
                let high = parse_hex(parts.next()?)?;
                let low = parse_hex(parts.next()?)?;
                luid = Some(u64::from(high) << 32 | u64::from(low));
            }
            "phys" => phys = parts.next()?.parse().ok()?,
            "eng" => engine = Some(parts.next()?.parse().ok()?),
            // The kind of engine ends the name, and may hold anything.
            _ => break,
        }
    }
    Some(Instance {
        pid,
        luid: luid?,
        engine: (phys, engine),
    })
}

fn parse_hex(text: &str) -> Option<u32> {
    u32::from_str_radix(text.strip_prefix("0x")?, 16).ok()
}

/// How busy each adapter is: the busiest of its engines, each summed over the processes that use
/// it, which is the figure Task Manager shows.
fn load_by_adapter(engine_pct: &[(String, f64)]) -> HashMap<u64, f64> {
    let mut engines: HashMap<(u64, (u32, Option<u32>)), f64> = HashMap::new();
    for (name, pct) in engine_pct {
        if let Some(instance) = parse_instance(name)
            && pct.is_finite()
            && *pct >= 0.0
        {
            *engines.entry((instance.luid, instance.engine)).or_default() += pct;
        }
    }
    let mut out = HashMap::new();
    for ((luid, _), pct) in engines {
        let busiest: &mut f64 = out.entry(luid).or_default();
        *busiest = busiest.max(pct.min(100.0));
    }
    out
}

fn bytes_by_adapter(counter: &[(String, f64)]) -> HashMap<u64, u64> {
    let mut out: HashMap<u64, u64> = HashMap::new();
    for (name, bytes) in counter {
        if let Some(instance) = parse_instance(name) {
            let sum = out.entry(instance.luid).or_default();
            *sum = sum.saturating_add(*bytes as u64);
        }
    }
    out
}

/// Graphics memory by process id from `GPU Process Memory(*)\Dedicated Usage`, summed over cards.
pub fn parse_windows_gpu_process_memory(counter: &[(String, f64)]) -> HashMap<u32, u64> {
    let mut out: HashMap<u32, u64> = HashMap::new();
    for (name, bytes) in counter {
        if let Some(pid) = parse_instance(name).and_then(|instance| instance.pid)
            && *bytes >= 1.0
        {
            let sum = out.entry(pid).or_default();
            *sum = sum.saturating_add(*bytes as u64);
        }
    }
    out
}

/// The graphics cards among `adapters`, with what `counters` says about each.
///
/// Ids count the cards in the order Windows lists them, since a `luid` does not outlive a restart.
pub fn describe_windows_gpus(
    adapters: &[WindowsAdapter],
    counters: &WindowsGpuCounters,
) -> Vec<Gpu> {
    let load = load_by_adapter(&counters.engine_pct);
    let dedicated = bytes_by_adapter(&counters.dedicated_bytes);
    let shared = bytes_by_adapter(&counters.shared_bytes);
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for adapter in adapters {
        // One that says neither its name nor its maker is nothing to show.
        let named = adapter.vendor_id != 0 || !adapter.name.trim().is_empty();
        let card = named
            && adapter
                .kind
                .is_none_or(|kind| kind & (KIND_RENDERS | KIND_SOFTWARE) == KIND_RENDERS);
        if !card || adapter.vendor_id == VENDOR_MICROSOFT || seen.contains(&adapter.luid) {
            continue;
        }
        seen.push(adapter.luid);
        let vendor = match adapter.vendor_id {
            0x10de => Some("nvidia"),
            0x1002 | 0x1022 => Some("amd"),
            0x8086 => Some("intel"),
            0x5143 | 0x4d4f_4351 => Some("qualcomm"),
            _ => None,
        };
        let memory_shared = adapter.dedicated_memory <= SHARED_MEMORY_CARD;
        let own = dedicated.get(&adapter.luid).copied();
        let memory_used = if memory_shared {
            match (own, shared.get(&adapter.luid).copied()) {
                (Some(own), Some(shared)) => Some(own.saturating_add(shared)),
                (own, shared) => own.or(shared),
            }
        } else {
            own
        };
        let temperature = f64::from(adapter.temperature_decicelsius) / 10.0;
        out.push(Gpu {
            id: format!("gpu:{}", out.len()),
            name: match adapter.name.trim() {
                "" => "GPU".to_owned(),
                name => name.to_owned(),
            },
            vendor: vendor.map(str::to_owned),
            memory_total: (!memory_shared).then_some(adapter.dedicated_memory),
            memory_used,
            memory_shared,
            // A card nothing uses has no instance, and that is a reading of its own as long as the
            // counter answers at all.
            utilization_pct: (!counters.engine_pct.is_empty())
                .then(|| round1(load.get(&adapter.luid).copied().unwrap_or(0.0))),
            temperature_c: (temperature > 0.0 && temperature < 150.0).then(|| round1(temperature)),
            power_w: None,
            fan_pct: None,
            fan_rpm: (1..50_000)
                .contains(&adapter.fan_rpm)
                .then_some(adapter.fan_rpm),
        });
    }
    out
}

/// Joins what `nvidia-smi` and Windows itself say about the cards. NVIDIA's own tool knows more
/// about its cards, so its rows replace those of Windows; without it they still show.
pub fn classify_windows_gpus(
    nvidia: Vec<Gpu>,
    nvidia_status: ProbeStatus,
    adapters: Vec<Gpu>,
    adapters_status: ProbeStatus,
) -> (Vec<Gpu>, Vec<Unreported>) {
    let gpus = merge_gpus(nvidia, adapters);
    let mut reasons = Vec::new();
    if gpus.is_empty() || gpus.iter().any(|gpu| gpu.utilization_pct.is_none()) {
        for status in [adapters_status, nvidia_status] {
            match status {
                ProbeStatus::TimedOut => reasons.push(UnreportedReason::TimedOut),
                ProbeStatus::Busy => reasons.push(UnreportedReason::Busy),
                ProbeStatus::Done => {}
            }
        }
        if reasons.is_empty() && !gpus.is_empty() {
            reasons.push(UnreportedReason::NotExposed);
        }
    }
    let mut unreported = Vec::new();
    push_unreported_unique(
        &mut unreported,
        reasons.into_iter().map(|reason| Unreported {
            part: UnreportedPart::GpuLoad,
            reason,
        }),
    );
    (gpus, unreported)
}

/// The calls into Windows.
#[cfg(windows)]
pub(super) mod probe {
    use std::time::Duration;

    use windows::Wdk::Graphics::Direct3D::{
        D3DKMT_ADAPTER_PERFDATA, D3DKMT_ADAPTERINFO, D3DKMT_ADAPTERREGISTRYINFO,
        D3DKMT_CLOSEADAPTER, D3DKMT_DRIVER_DESCRIPTION, D3DKMT_ENUMADAPTERS2,
        D3DKMT_QUERY_DEVICE_IDS, D3DKMT_QUERYADAPTERINFO, D3DKMT_SEGMENTSIZEINFO,
        D3DKMTCloseAdapter, D3DKMTEnumAdapters2, D3DKMTQueryAdapterInfo,
        KMTQAITYPE_ADAPTERPERFDATA, KMTQAITYPE_ADAPTERREGISTRYINFO, KMTQAITYPE_ADAPTERTYPE,
        KMTQAITYPE_DRIVER_DESCRIPTION, KMTQAITYPE_GETSEGMENTSIZE,
        KMTQAITYPE_PHYSICALADAPTERDEVICEIDS, KMTQUERYADAPTERINFOTYPE,
    };
    use windows::Win32::System::Performance::{
        PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
        PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
        PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
    };
    use windows::core::{PCWSTR, w};

    use super::{WindowsAdapter, WindowsGpuCounters, describe_windows_gpus};
    use crate::hardware::Gpu;

    /// Between the two samples a load is worked out from, as long as the processor's are apart.
    const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
    /// More adapters than any machine has.
    const MAX_ADAPTERS: usize = 64;

    /// Every graphics card with its load, memory, temperature and fan. Takes the time between two
    /// samples, unless there is no card to sample.
    pub(in crate::hardware) fn gpus() -> Vec<Gpu> {
        let adapters = adapters();
        if describe_windows_gpus(&adapters, &WindowsGpuCounters::default()).is_empty() {
            return Vec::new();
        }
        describe_windows_gpus(&adapters, &counters().unwrap_or_default())
    }

    /// `GPU Process Memory(*)\Dedicated Usage`, or nothing where Windows has no such counter.
    pub(in crate::hardware) fn process_memory() -> Option<Vec<(String, f64)>> {
        let query = Query::open()?;
        let counter = query.add(w!(r"\GPU Process Memory(*)\Dedicated Usage"))?;
        query.collect().then(|| query.read(counter))
    }

    #[allow(unsafe_code)]
    fn adapters() -> Vec<WindowsAdapter> {
        let mut found = [D3DKMT_ADAPTERINFO::default(); MAX_ADAPTERS];
        let mut list = D3DKMT_ENUMADAPTERS2 {
            NumAdapters: u32::try_from(MAX_ADAPTERS).unwrap_or(0),
            pAdapters: found.as_mut_ptr(),
        };
        // SAFETY: `list` names a writable array of as many entries as it says, which outlives the
        // call. Each entry it fills holds an adapter that [`Adapter`] closes below.
        if unsafe { D3DKMTEnumAdapters2(&raw mut list) }.is_err() {
            return Vec::new();
        }
        found
            .iter()
            .take(usize::try_from(list.NumAdapters).unwrap_or(0))
            .map(|info| {
                let luid = u64::from(info.AdapterLuid.HighPart.cast_unsigned()) << 32
                    | u64::from(info.AdapterLuid.LowPart);
                Adapter(info.hAdapter).describe(luid)
            })
            .collect()
    }

    /// An adapter the graphics kernel opened for this process, closed when it goes.
    struct Adapter(u32);

    impl Adapter {
        fn describe(&self, luid: u64) -> WindowsAdapter {
            let named: Option<D3DKMT_ADAPTERREGISTRYINFO> =
                self.ask(KMTQAITYPE_ADAPTERREGISTRYINFO);
            // The driver's own words where the registry has none, as for Windows' own renderer.
            let name = named
                .map(|named| text(&named.AdapterString))
                .filter(|name| !name.trim().is_empty())
                .or_else(|| {
                    self.ask::<D3DKMT_DRIVER_DESCRIPTION>(KMTQAITYPE_DRIVER_DESCRIPTION)
                        .map(|driver| text(&driver.DriverDescription))
                })
                .unwrap_or_default();
            let ids: Option<D3DKMT_QUERY_DEVICE_IDS> =
                self.ask(KMTQAITYPE_PHYSICALADAPTERDEVICEIDS);
            let size: Option<D3DKMT_SEGMENTSIZEINFO> = self.ask(KMTQAITYPE_GETSEGMENTSIZE);
            // Windows 10 1803 and later, and only from drivers that measure it.
            let driver: D3DKMT_ADAPTER_PERFDATA =
                self.ask(KMTQAITYPE_ADAPTERPERFDATA).unwrap_or_default();
            WindowsAdapter {
                luid,
                name,
                vendor_id: ids.map_or(0, |ids| ids.DeviceIds.VendorID),
                kind: self.ask(KMTQAITYPE_ADAPTERTYPE),
                dedicated_memory: size.map_or(0, |size| size.DedicatedVideoMemorySize),
                temperature_decicelsius: driver.Temperature,
                fan_rpm: driver.FanRPM,
            }
        }

        /// Asks for the structure that belongs to `kind`, for the first card of a linked group.
        #[allow(unsafe_code)]
        fn ask<T: Copy + Default>(&self, kind: KMTQUERYADAPTERINFOTYPE) -> Option<T> {
            let mut answer = T::default();
            let mut query = D3DKMT_QUERYADAPTERINFO {
                hAdapter: self.0,
                Type: kind,
                pPrivateDriverData: (&raw mut answer).cast(),
                PrivateDriverDataSize: u32::try_from(size_of::<T>()).ok()?,
            };
            // SAFETY: `query` names an open adapter and a writable buffer with its true size, which
            // outlives the call. Every `T` above is plain integers, so any answer is a valid one.
            unsafe { D3DKMTQueryAdapterInfo(&raw mut query) }
                .is_ok()
                .then_some(answer)
        }
    }

    /// What comes before the NUL.
    fn text(units: &[u16]) -> String {
        let end = units.iter().position(|&unit| unit == 0);
        String::from_utf16_lossy(&units[..end.unwrap_or(units.len())])
    }

    impl Drop for Adapter {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            let close = D3DKMT_CLOSEADAPTER { hAdapter: self.0 };
            // SAFETY: closes the handle the listing opened, once.
            let _ = unsafe { D3DKMTCloseAdapter(&raw const close) };
        }
    }

    fn counters() -> Option<WindowsGpuCounters> {
        let query = Query::open()?;
        let engine = query.add(w!(r"\GPU Engine(*)\Utilization Percentage"));
        let dedicated = query.add(w!(r"\GPU Adapter Memory(*)\Dedicated Usage"));
        let shared = query.add(w!(r"\GPU Adapter Memory(*)\Shared Usage"));
        if !query.collect() {
            return None;
        }
        let mut engine_pct = Vec::new();
        if let Some(engine) = engine {
            std::thread::sleep(SAMPLE_INTERVAL);
            if query.collect() {
                engine_pct = query.read(engine);
            }
        }
        Some(WindowsGpuCounters {
            engine_pct,
            dedicated_bytes: dedicated.map_or_else(Vec::new, |counter| query.read(counter)),
            shared_bytes: shared.map_or_else(Vec::new, |counter| query.read(counter)),
        })
    }

    /// An open performance counter query, closed with its counters when it goes.
    struct Query(PDH_HQUERY);

    impl Query {
        #[allow(unsafe_code)]
        fn open() -> Option<Query> {
            let mut query = PDH_HQUERY::default();
            // SAFETY: no data source means the running system, and `query` is a writable handle.
            (unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &raw mut query) } == 0).then(|| Query(query))
        }

        /// Adds a counter by its English name, whatever the language of this Windows.
        #[allow(unsafe_code)]
        fn add(&self, path: PCWSTR) -> Option<PDH_HCOUNTER> {
            let mut counter = PDH_HCOUNTER::default();
            // SAFETY: the query is open, `path` is a literal that ends in NUL, and `counter` is a
            // writable handle, which closing the query frees.
            (unsafe { PdhAddEnglishCounterW(self.0, path, 0, &raw mut counter) } == 0)
                .then_some(counter)
        }

        #[allow(unsafe_code)]
        fn collect(&self) -> bool {
            // SAFETY: the query is open.
            unsafe { PdhCollectQueryData(self.0) == 0 }
        }

        /// Every instance of `counter` that has a valid value, by name.
        #[allow(unsafe_code)]
        fn read(&self, counter: PDH_HCOUNTER) -> Vec<(String, f64)> {
            let mut bytes = 0u32;
            let mut count = 0u32;
            // SAFETY: without a buffer the call only writes the size it would need.
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    counter,
                    PDH_FMT_DOUBLE,
                    &raw mut bytes,
                    &raw mut count,
                    None,
                )
            };
            if status != PDH_MORE_DATA || bytes == 0 {
                return Vec::new();
            }
            // The names lie behind the items in the same buffer, so it is counted in bytes and
            // allocated in items, which have the alignment it needs.
            let item = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let Ok(size) = usize::try_from(bytes) else {
                return Vec::new();
            };
            let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); size.div_ceil(item)];
            // SAFETY: `items` is writable and holds at least the `bytes` the call is told of. The
            // query is not collected in between, so what was measured above still fits.
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    counter,
                    PDH_FMT_DOUBLE,
                    &raw mut bytes,
                    &raw mut count,
                    Some(items.as_mut_ptr()),
                )
            };
            if status != 0 {
                return Vec::new();
            }
            items
                .iter()
                .take(usize::try_from(count).unwrap_or(0))
                .filter(|item| {
                    matches!(
                        item.FmtValue.CStatus,
                        PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
                    )
                })
                .filter_map(|item| {
                    // SAFETY: the call succeeded, so the first `count` items are written, each name
                    // points at a string in `items` that ends in NUL, and the value is the double
                    // that was asked for.
                    unsafe {
                        Some((
                            item.szName.to_string().ok()?,
                            item.FmtValue.Anonymous.doubleValue,
                        ))
                    }
                })
                .collect()
        }
    }

    impl Drop for Query {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: closes the query opened in `open`, once.
            unsafe { PdhCloseQuery(self.0) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Windows itself brings a renderer, so a machine without a graphics card has one to ask.
        #[test]
        fn the_adapters_windows_lists_say_their_name() {
            let adapters = adapters();
            assert!(
                adapters.is_empty() || adapters.iter().any(|adapter| !adapter.name.is_empty()),
                "{adapters:?}"
            );
        }

        /// Any machine: a runner has no graphics card, and a virtual one must not pass for one.
        #[test]
        fn reading_the_cards_of_this_machine_answers_and_is_plausible() {
            for gpu in gpus() {
                assert!(gpu.id.starts_with("gpu:"), "{gpu:?}");
                assert!(!gpu.name.contains("Microsoft"), "{gpu:?}");
                assert!(
                    gpu.utilization_pct
                        .is_none_or(|pct| (0.0..=100.0).contains(&pct)),
                    "{gpu:?}"
                );
            }
        }

        /// The same way of reading, on a counter every Windows has, with an instance per processor.
        #[test]
        fn a_counter_with_many_instances_is_read_by_name() {
            let query = Query::open().expect("a query");
            let counter = query
                .add(w!(r"\Processor Information(*)\% Processor Time"))
                .expect("the processor counter");
            assert!(query.collect());
            std::thread::sleep(SAMPLE_INTERVAL);
            assert!(query.collect());
            let values = query.read(counter);
            assert!(
                values.iter().any(|(name, _)| name == "_Total"),
                "{values:?}"
            );
            assert!(values.iter().all(|(_, pct)| pct.is_finite()), "{values:?}");
        }

        #[test]
        fn a_counter_windows_does_not_have_is_none() {
            let query = Query::open().expect("a query");
            assert!(
                query
                    .add(w!(r"\No Such Object(*)\No Such Counter"))
                    .is_none()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMD: u64 = 0xD1F4;
    const INTEL: u64 = 0x1_0000_A2B3;

    fn adapter(luid: u64, vendor_id: u32, name: &str, dedicated_memory: u64) -> WindowsAdapter {
        WindowsAdapter {
            luid,
            name: name.to_owned(),
            vendor_id,
            dedicated_memory,
            ..WindowsAdapter::default()
        }
    }

    fn counter(rows: &[(&str, f64)]) -> Vec<(String, f64)> {
        rows.iter()
            .map(|(name, value)| ((*name).to_owned(), *value))
            .collect()
    }

    fn sample() -> WindowsGpuCounters {
        WindowsGpuCounters {
            engine_pct: counter(&[
                (
                    "pid_100_luid_0x00000000_0x0000D1F4_phys_0_eng_0_engtype_3D",
                    20.5,
                ),
                (
                    "pid_200_luid_0x00000000_0x0000D1F4_phys_0_eng_0_engtype_3D",
                    30.0,
                ),
                (
                    "pid_200_luid_0x00000000_0x0000D1F4_phys_0_eng_5_engtype_VideoDecode",
                    12.0,
                ),
                (
                    "pid_100_luid_0x00000001_0x0000A2B3_phys_0_eng_0_engtype_3D",
                    70.0,
                ),
                (
                    "pid_200_luid_0x00000001_0x0000A2B3_phys_0_eng_0_engtype_3D",
                    60.0,
                ),
                ("_Total", 99.0),
            ]),
            dedicated_bytes: counter(&[
                ("luid_0x00000000_0x0000D1F4_phys_0", 2048.0),
                ("luid_0x00000001_0x0000A2B3_phys_0", 100.0),
            ]),
            shared_bytes: counter(&[
                ("luid_0x00000000_0x0000D1F4_phys_0", 7.0),
                ("luid_0x00000001_0x0000A2B3_phys_0", 900.0),
            ]),
        }
    }

    #[test]
    fn instance_names_give_process_card_and_engine() {
        assert_eq!(
            parse_instance("pid_4321_luid_0x00000001_0x0000A2B3_phys_1_eng_12_engtype_Copy_2"),
            Some(Instance {
                pid: Some(4321),
                luid: INTEL,
                engine: (1, Some(12)),
            })
        );
        assert_eq!(
            parse_instance("luid_0x00000000_0x0000d1f4_phys_0"),
            Some(Instance {
                pid: None,
                luid: AMD,
                engine: (0, None),
            })
        );
        for bad in [
            "",
            "_Total",
            "pid_1",
            "pid_x_luid_0x0_0x1",
            "luid_0x0",
            "luid_1_2",
        ] {
            assert_eq!(parse_instance(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_cards_load_is_its_busiest_engine_over_all_processes() {
        let adapters = [
            WindowsAdapter {
                temperature_decicelsius: 534,
                fan_rpm: 1200,
                ..adapter(AMD, 0x1002, "AMD Radeon RX 7800 XT", 16_384 * MIB)
            },
            adapter(INTEL, 0x8086, "Intel(R) UHD Graphics 770", 128 * MIB),
        ];
        let gpus = describe_windows_gpus(&adapters, &sample());
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].id, "gpu:0");
        assert_eq!(gpus[0].vendor.as_deref(), Some("amd"));
        assert_eq!(gpus[0].utilization_pct, Some(50.5));
        assert_eq!(gpus[0].memory_total, Some(16_384 * MIB));
        assert_eq!(gpus[0].memory_used, Some(2048));
        assert!(!gpus[0].memory_shared);
        assert_eq!(gpus[0].temperature_c, Some(53.4));
        assert_eq!(gpus[0].fan_rpm, Some(1200));
        // Graphics in the processor work in the machine's memory, as on Linux and macOS.
        assert_eq!(gpus[1].vendor.as_deref(), Some("intel"));
        assert_eq!(gpus[1].utilization_pct, Some(100.0));
        assert!(gpus[1].memory_shared);
        assert_eq!(gpus[1].memory_total, None);
        assert_eq!(gpus[1].memory_used, Some(1000));
        assert_eq!(gpus[1].temperature_c, None);
        assert_eq!(gpus[1].fan_rpm, None);
    }

    #[test]
    fn what_windows_draws_with_itself_is_no_card() {
        let of_kind = |kind, luid, name| WindowsAdapter {
            kind: Some(kind),
            ..adapter(luid, 0x8086, name, 0)
        };
        let adapters = [
            adapter(2, 0x1414, "Microsoft Basic Render Driver", 0),
            adapter(5, 0, "", 0),
            of_kind(0b0111, 3, "A software renderer"),
            of_kind(0b0100_0010, 4, "A virtual screen"),
            WindowsAdapter {
                kind: Some(0b0001_0011),
                ..adapter(AMD, 0x1002, "AMD Radeon", 8192 * MIB)
            },
            adapter(AMD, 0x1002, "AMD Radeon", 8192 * MIB),
        ];
        let gpus = describe_windows_gpus(&adapters, &WindowsGpuCounters::default());
        assert_eq!(gpus.len(), 1);
        // No counter answered, so nothing is claimed about the load.
        assert_eq!(gpus[0].utilization_pct, None);
    }

    #[test]
    fn a_card_nothing_uses_is_idle_when_the_counter_answers() {
        let gpus =
            describe_windows_gpus(&[adapter(7, 0x1002, "AMD Radeon", 8192 * MIB)], &sample());
        assert_eq!(gpus[0].utilization_pct, Some(0.0));
    }

    #[test]
    fn process_memory_sums_over_cards_and_leaves_out_zero() {
        let memory = parse_windows_gpu_process_memory(&counter(&[
            ("pid_100_luid_0x00000000_0x0000D1F4_phys_0", 4096.0),
            ("pid_100_luid_0x00000001_0x0000A2B3_phys_0", 1024.0),
            ("pid_200_luid_0x00000000_0x0000D1F4_phys_0", 0.0),
            ("luid_0x00000000_0x0000D1F4_phys_0", 9.0),
        ]));
        assert_eq!(memory, HashMap::from([(100, 5120)]));
    }

    #[test]
    fn nvidia_rows_replace_those_of_windows_and_a_missing_tool_hides_no_card() {
        let windows = || {
            describe_windows_gpus(
                &[
                    adapter(AMD, 0x10de, "NVIDIA GeForce RTX 4070", 12_288 * MIB),
                    adapter(INTEL, 0x8086, "Intel(R) UHD Graphics", 128 * MIB),
                ],
                &sample(),
            )
        };
        let smi = || {
            super::super::parse_nvidia_gpus(
                "0, NVIDIA GeForce RTX 4070, 12282, 1024, 7, 42, 31.25, 35\n",
            )
        };
        let (both, unreported) =
            classify_windows_gpus(smi(), ProbeStatus::Done, windows(), ProbeStatus::Done);
        let ids = |gpus: &[Gpu]| gpus.iter().map(|gpu| gpu.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&both), ["nvidia:0", "gpu:1"]);
        assert!(unreported.is_empty());

        // No nvidia-smi, or one that hangs: Windows still knows the card.
        for status in [ProbeStatus::Done, ProbeStatus::TimedOut] {
            let (gpus, unreported) =
                classify_windows_gpus(Vec::new(), status, windows(), ProbeStatus::Done);
            assert_eq!(ids(&gpus), ["gpu:0", "gpu:1"]);
            assert!(unreported.is_empty());
        }

        let (gpus, unreported) =
            classify_windows_gpus(smi(), ProbeStatus::Done, Vec::new(), ProbeStatus::TimedOut);
        assert_eq!(ids(&gpus), ["nvidia:0"]);
        assert!(unreported.is_empty());

        // Nothing came back in time, or a card came without its load: the reason is named.
        let reason = |gpus, status| {
            classify_windows_gpus(Vec::new(), ProbeStatus::Done, gpus, status)
                .1
                .first()
                .map(|unreported| unreported.reason)
        };
        assert_eq!(
            reason(Vec::new(), ProbeStatus::TimedOut),
            Some(UnreportedReason::TimedOut)
        );
        assert_eq!(reason(Vec::new(), ProbeStatus::Done), None);
        let silent = describe_windows_gpus(
            &[adapter(AMD, 0x1002, "AMD Radeon", 8192 * MIB)],
            &WindowsGpuCounters::default(),
        );
        assert_eq!(
            reason(silent, ProbeStatus::Done),
            Some(UnreportedReason::NotExposed)
        );
    }
}
