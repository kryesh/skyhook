//! How loaded a machine is: the totals of its processor, memory and storage, as it reads
//! them of itself. They are information only, and say nothing of who uses the machine.

use serde::{Deserialize, Serialize};

/// A machine's totals, as it read them last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTotals {
    pub cpu: Cpu,
    pub memory: Memory,
    /// None until it has been read, and while it cannot be.
    pub storage: Option<Storage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cpu {
    /// The share of every core's time spent busy since the reading before.
    pub share: Permille,
    pub cores: u16,
    /// The one-minute load average; none on Windows, which keeps none.
    pub load: Option<Load>,
}

/// Bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub used: u64,
    pub total: u64,
    /// The swap in use; none on Windows, which counts its page file with its memory.
    pub swap: Option<u64>,
}

/// The filesystem holding the home directory of the user the machine's daemon or
/// command line runs as, where every relative workspace of the machine resolves, in
/// bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Storage {
    pub used: u64,
    pub total: u64,
}

/// Thousandths of a whole, at most the whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct Permille(u16);

#[derive(Debug, thiserror::Error)]
#[error("a share of {0} thousandths is more than the whole")]
pub struct OverWhole(u16);

impl Permille {
    pub const WHOLE: Self = Self(1000);

    /// `part` of `whole`, rounded down, whatever their size; none of nothing.
    pub fn of(part: u64, whole: u64) -> Self {
        let share = u128::from(part.min(whole)) * 1000 / u128::from(whole.max(1));
        Self(u16::try_from(share).expect("a share of the whole is at most 1000"))
    }
}

impl TryFrom<u16> for Permille {
    type Error = OverWhole;

    fn try_from(share: u16) -> Result<Self, OverWhole> {
        match share <= Self::WHOLE.0 {
            true => Ok(Self(share)),
            false => Err(OverWhole(share)),
        }
    }
}

impl From<Permille> for u16 {
    fn from(share: Permille) -> Self {
        share.0
    }
}

/// A load average in hundredths of a task, the precision Linux reports it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Load(pub u32);

impl HostTotals {
    /// Whether these show a change from `told` worth telling: a count or a total changed,
    /// a figure came or went, or a figure moved by at least a hundredth of the whole it
    /// is a part of. The share and the load are parts of the processor's capacity, a load
    /// of one task for each core being all of it; the memory and swap in use are parts of
    /// the memory, and the storage used is of the storage.
    pub fn changed_from(&self, told: &Self) -> bool {
        let moved =
            |now: u64, then: u64, whole: u64| now.abs_diff(then) >= whole.div_ceil(100).max(1);
        let (cpu, then) = (&self.cpu, &told.cpu);
        let cores = u64::from(cpu.cores);
        let load = match (cpu.load, then.load) {
            (Some(now), Some(then)) => moved(now.0.into(), then.0.into(), 100 * cores),
            (now, then) => now != then,
        };
        let (memory, was) = (&self.memory, &told.memory);
        let swap = match (memory.swap, was.swap) {
            (Some(now), Some(then)) => moved(now, then, memory.total),
            (now, then) => now != then,
        };
        let storage = match (&self.storage, &told.storage) {
            (Some(now), Some(then)) => {
                now.total != then.total || moved(now.used, then.used, now.total)
            }
            (now, then) => now.is_some() != then.is_some(),
        };
        cpu.cores != then.cores
            || memory.total != was.total
            || moved(
                cpu.share.0.into(),
                then.share.0.into(),
                Permille::WHOLE.0.into(),
            )
            || load
            || moved(memory.used, was.used, memory.total)
            || swap
            || storage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Totals are told again once a figure moves by a hundredth of its whole from what
    /// was told, or a count or total changes, or a figure comes or goes; smaller moves are
    /// not news.
    #[test]
    fn totals_change_by_a_hundredth_of_their_whole() {
        let told = HostTotals {
            cpu: Cpu {
                share: Permille(100),
                cores: 4,
                load: Some(Load(100)),
            },
            memory: Memory {
                used: 5_000,
                total: 10_000,
                swap: Some(0),
            },
            storage: Some(Storage {
                used: 50_000,
                total: 100_000,
            }),
        };
        let with = |change: fn(&mut HostTotals)| {
            let mut totals = told.clone();
            change(&mut totals);
            totals.changed_from(&told)
        };
        assert!(!with(|_| {}));
        assert!(!with(|totals| totals.cpu.share = Permille(109)));
        assert!(with(|totals| totals.cpu.share = Permille(90)));
        assert!(!with(|totals| totals.cpu.load = Some(Load(103))));
        assert!(with(|totals| totals.cpu.load = Some(Load(104))));
        assert!(with(|totals| totals.cpu.load = None));
        assert!(!with(|totals| totals.memory.used = 5_099));
        assert!(with(|totals| totals.memory.swap = Some(100)));
        assert!(!with(
            |totals| totals.storage.as_mut().unwrap().used = 50_999
        ));
        assert!(with(|totals| totals.storage.as_mut().unwrap().used = 49_000));
        assert!(with(|totals| totals.storage = None));
        assert!(with(|totals| totals.storage.as_mut().unwrap().total += 1));
        assert!(with(|totals| totals.cpu.cores = 8));
    }

    /// A share is right however large its counts, as a first reading of a long-running
    /// machine with many cores counts them in a fine tick.
    #[test]
    fn a_share_of_any_counts_is_its_thousandths() {
        assert_eq!(Permille::of(u64::MAX / 2, u64::MAX), Permille(499));
        assert_eq!(Permille::of(1, 0), Permille(0));
    }

    #[test]
    fn a_share_above_the_whole_is_refused_as_it_is_decoded() {
        let decoded = |share: u16| serde_json::from_value::<Permille>(share.into());
        assert_eq!(decoded(1000).unwrap(), Permille::WHOLE);
        assert!(decoded(1001).is_err());
    }
}
