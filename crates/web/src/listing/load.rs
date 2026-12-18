//! A host's load as its views show it: each measure as a share of its whole with the words
//! beside it, and the trend a front end keeps of them from what it is told, the server
//! keeping none.
use std::collections::{HashMap, VecDeque};

use skyhook_base::host::HostTotals;

use skyhook_display::HostId;

const GIB: f64 = (1u64 << 30) as f64;

/// One measure of a host's load: how much of its whole is in use, and what is said of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Measure {
    pub value: f64,
    pub total: f64,
    /// Beside its title: what the measure is out of.
    pub aside: String,
    /// Under it, where more is to be said.
    pub foot: Option<String>,
}

impl Measure {
    /// What it is in use, in whole hundredths of its whole.
    pub fn percent(&self) -> u32 {
        match self.total > 0.0 {
            true => (self.value / self.total * 100.0).round() as u32,
            false => 0,
        }
    }
}

/// A host's processor, memory and, once read, storage.
#[derive(Clone, Debug, PartialEq)]
pub struct Load {
    pub cpu: Measure,
    pub memory: Measure,
    pub storage: Option<Measure>,
}

impl Load {
    pub fn of(totals: &HostTotals) -> Self {
        let cpu = &totals.cpu;
        let cores = match cpu.cores {
            1 => "1 core".to_owned(),
            n => format!("{n} cores"),
        };
        let aside = match cpu.load {
            Some(load) => format!("{cores} · load {:.1}", f64::from(load.0) / 100.0),
            None => cores,
        };
        let memory = &totals.memory;
        let swap = memory.swap.filter(|swap| *swap > 0);
        Self {
            cpu: Measure {
                value: f64::from(u16::from(cpu.share)) / 10.0,
                total: 100.0,
                aside,
                foot: None,
            },
            memory: Measure {
                value: gib(memory.used),
                total: gib(memory.total),
                aside: format!("{} of {} GiB", words(memory.used), words(memory.total)),
                foot: swap.map(|swap| format!("{} GiB of swap in use", words(swap))),
            },
            storage: totals.storage.as_ref().map(|storage| {
                let free = storage.total.saturating_sub(storage.used);
                Measure {
                    value: gib(storage.used),
                    total: gib(storage.total),
                    aside: String::new(),
                    foot: Some(format!(
                        "{} GiB free of {} GiB",
                        words(free),
                        words(storage.total)
                    )),
                }
            }),
        }
    }
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / GIB
}

/// `bytes` in GiB to a tenth, a whole number without its tenths.
fn words(bytes: u64) -> String {
    let tenths = (gib(bytes) * 10.0).round() / 10.0;
    match tenths.fract() == 0.0 {
        true => format!("{tenths:.0}"),
        false => format!("{tenths:.1}"),
    }
}

/// How many of a host's readings its trend keeps.
pub const TREND: usize = 30;

/// What a front end has been told of each host's processor and memory since it began to
/// listen, the newest last, a few readings each.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trends(HashMap<HostId, Trend>);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trend {
    told: Option<HostTotals>,
    pub cpu: VecDeque<f64>,
    pub memory: VecDeque<f64>,
}

impl Trends {
    /// Keep `totals` as `host`'s newest reading, unless they are what it was last told.
    /// Whether it was kept.
    pub fn observe(&mut self, host: HostId, totals: &HostTotals) -> bool {
        let trend = self.0.entry(host).or_default();
        if trend.told.as_ref() == Some(totals) {
            return false;
        }
        let load = Load::of(totals);
        for (readings, measure) in [
            (&mut trend.cpu, &load.cpu),
            (&mut trend.memory, &load.memory),
        ] {
            if readings.len() == TREND {
                readings.pop_front();
            }
            readings.push_back(f64::from(measure.percent()));
        }
        trend.told = Some(totals.clone());
        true
    }

    pub fn of(&self, host: HostId) -> Option<&Trend> {
        self.0.get(&host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::host::{Cpu, Load as Average, Memory, Permille, Storage};
    use skyhook_display::MachineId;

    fn totals(share: u16, load: Option<u32>, swap: Option<u64>) -> HostTotals {
        HostTotals {
            cpu: Cpu {
                share: Permille::try_from(share).unwrap(),
                cores: 16,
                load: load.map(Average),
            },
            memory: Memory {
                used: (412 << 30) / 10,
                total: 64 << 30,
                swap,
            },
            storage: Some(Storage {
                used: 412 << 30,
                total: 500 << 30,
            }),
        }
    }

    /// Each measure says what it is out of in a person's units, and the rest under it:
    /// the swap in use where any is, the storage left.
    #[test]
    fn a_hosts_load_says_each_measure_in_its_units() {
        let load = Load::of(&totals(862, Some(1382), Some(1 << 29)));
        assert_eq!(
            (load.cpu.percent(), load.cpu.aside.as_str()),
            (86, "16 cores · load 13.8")
        );
        assert_eq!(load.memory.aside, "41.2 of 64 GiB");
        assert_eq!(load.memory.percent(), 64);
        assert_eq!(load.memory.foot.as_deref(), Some("0.5 GiB of swap in use"));
        let storage = load.storage.unwrap();
        assert_eq!(storage.foot.as_deref(), Some("88 GiB free of 500 GiB"));
        let windows = Load::of(&totals(120, None, None));
        assert_eq!(
            (windows.cpu.aside.as_str(), windows.memory.foot),
            ("16 cores", None)
        );
        assert_eq!(Load::of(&totals(120, None, Some(0))).memory.foot, None);
        let mut one = totals(120, None, None);
        one.cpu.cores = 1;
        assert_eq!(Load::of(&one).cpu.aside, "1 core");
    }

    /// A trend keeps each new reading of a host, not one it was told again, and only its
    /// newest few.
    #[test]
    fn a_trend_keeps_the_newest_readings_each_host_was_told() {
        let mut trends = Trends::default();
        let (one, two) = (HostId::Machine(MachineId(1)), HostId::Machine(MachineId(2)));
        assert!(trends.observe(one, &totals(100, None, None)));
        assert!(!trends.observe(one, &totals(100, None, None)));
        assert!(trends.observe(two, &totals(300, None, None)));
        for share in 0..=(TREND as u16) {
            trends.observe(one, &totals(share * 10, None, None));
        }
        let trend = trends.of(one).unwrap();
        assert_eq!(trend.cpu.len(), TREND);
        assert_eq!(
            (trend.cpu.front(), trend.cpu.back()),
            (Some(&1.0), Some(&30.0))
        );
        assert_eq!(trends.of(two).unwrap().cpu, [30.0]);
    }
}
