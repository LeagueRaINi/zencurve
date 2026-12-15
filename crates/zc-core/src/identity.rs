//! Machine identity (DESIGN.md I11): the board and CPU a boot runs on, and which stored
//! profile a boot gets. Pure: zc-hw reads the facts (`zc_hw::identity::read_identity`).
//!
//! The identifiers are [`Secret`]s: `Debug` prints `[redacted]`; only the store sees them.

use std::fmt;

use serde::{Deserialize, Serialize};

/// An identifier that must not leave the machine (a PPIN is a hardware serial number).
/// `Debug` is redacted; serde is the plain string, for the store.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    /// The raw value: for the store only, never for logs or open endpoints.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdStrength {
    Strong,
    Weak,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardIdKind {
    Uuid,
    Serial,
    /// The hardware address of a network adapter that is part of the PC.
    Nic,
    /// Vendor and board name only.
    Name,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardIdentity {
    pub vendor: String,
    pub name: String,
    pub id_kind: BoardIdKind,
    /// `product_uuid` (lowercase), `board_serial`, or the adapter's address
    /// (`aa:bb:cc:dd:ee:ff`); `None` for [`BoardIdKind::Name`].
    pub id: Option<Secret>,
}

impl BoardIdentity {
    pub fn strength(&self) -> IdStrength {
        match self.id_kind {
            BoardIdKind::Uuid | BoardIdKind::Serial | BoardIdKind::Nic => IdStrength::Strong,
            BoardIdKind::Name => IdStrength::Weak,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CpuIdKind {
    Ppin,
    Fingerprint,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuIdentity {
    pub model_name: String,
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
    pub id_kind: CpuIdKind,
    /// `0x…` (ppin) or `cppc:<highest_perf>,…` in BIOS core order (fingerprint).
    pub id: Option<Secret>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineIdentity {
    pub board: BoardIdentity,
    pub cpu: CpuIdentity,
}

/// Which profile a boot gets (api.md "Which profile a boot gets").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileChoice<K> {
    /// Board and CPU proven or not disproven the same (cases 1 and 3).
    Same(K),
    /// No profile has this board and CPU model (case 2).
    New,
    /// Board and model match, the CPU serial differs: a replaced CPU (case 4).
    NewCpu,
    /// Board and model match, no serial, ratings differ: the owner decides (case 5).
    Undecided(K),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pair {
    Unrelated,
    Same,
    NewCpu,
    Undecided,
}

fn compare(current: &MachineIdentity, profile: &MachineIdentity) -> Pair {
    let (b, p) = (&current.board, &profile.board);
    let board = b.vendor == p.vendor && b.name == p.name && b.id_kind == p.id_kind && b.id == p.id;
    let (c, q) = (&current.cpu, &profile.cpu);
    let model = c.model_name == q.model_name
        && (c.family, c.model, c.stepping) == (q.family, q.model, q.stepping);
    if !(board && model) {
        return Pair::Unrelated;
    }
    match (c.id_kind, q.id_kind) {
        (CpuIdKind::Ppin, CpuIdKind::Ppin) if c.id == q.id => Pair::Same,
        (CpuIdKind::Ppin, CpuIdKind::Ppin) => Pair::NewCpu,
        (CpuIdKind::Fingerprint, CpuIdKind::Fingerprint) if c.id == q.id => Pair::Same,
        // Nothing to compare on either side: nothing differs.
        (CpuIdKind::None, CpuIdKind::None) => Pair::Same,
        // Different ratings, or the firmware now exposes a different kind of id.
        (CpuIdKind::Fingerprint, CpuIdKind::Fingerprint)
        | (CpuIdKind::Ppin, CpuIdKind::Fingerprint | CpuIdKind::None)
        | (CpuIdKind::Fingerprint, CpuIdKind::Ppin | CpuIdKind::None)
        | (CpuIdKind::None, CpuIdKind::Ppin | CpuIdKind::Fingerprint) => Pair::Undecided,
    }
}

/// Chooses among stored profiles. `profiles`: (key, identity), most recently seen first; the
/// first match wins. Same beats Undecided beats NewCpu beats New.
pub fn choose_profile<'a, K: Copy>(
    current: &MachineIdentity,
    profiles: impl IntoIterator<Item = (K, &'a MachineIdentity)>,
) -> ProfileChoice<K> {
    let mut undecided = None;
    let mut new_cpu = false;
    for (key, profile) in profiles {
        match compare(current, profile) {
            Pair::Same => return ProfileChoice::Same(key),
            Pair::Undecided => {
                undecided.get_or_insert(key);
            }
            Pair::NewCpu => new_cpu = true,
            Pair::Unrelated => {}
        }
    }
    match (undecided, new_cpu) {
        (Some(key), _) => ProfileChoice::Undecided(key),
        (None, true) => ProfileChoice::NewCpu,
        (None, false) => ProfileChoice::New,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(board: &str, model: &str, kind: CpuIdKind, id: Option<&str>) -> MachineIdentity {
        MachineIdentity {
            board: BoardIdentity {
                vendor: "ASUSTeK COMPUTER INC.".into(),
                name: "PRIME B650M-K".into(),
                id_kind: BoardIdKind::Uuid,
                id: Some(Secret::new(board)),
            },
            cpu: CpuIdentity {
                model_name: model.into(),
                family: 0x19,
                model: 0x61,
                stepping: 2,
                id_kind: kind,
                id: id.map(Secret::new),
            },
        }
    }

    #[test]
    fn which_profile_a_boot_gets() {
        use CpuIdKind::{Fingerprint, None as NoId, Ppin};
        let x7 = "AMD Ryzen 7 7700X 8-Core Processor";
        let x9 = "AMD Ryzen 9 7950X 16-Core Processor";
        let stored = [
            (1, ident("uuid-a", x7, Ppin, Some("0xaaa"))),
            (2, ident("uuid-b", x7, Fingerprint, Some("cppc:166,161"))),
            (3, ident("uuid-c", x7, NoId, None)),
        ];
        let profiles = || stored.iter().map(|(k, p)| (*k, p));
        let cases = [
            (
                "1: board and serial match",
                ident("uuid-a", x7, Ppin, Some("0xaaa")),
                ProfileChoice::Same(1),
            ),
            (
                "2: unknown board",
                ident("uuid-z", x7, Ppin, Some("0xaaa")),
                ProfileChoice::New,
            ),
            (
                "2: other CPU model",
                ident("uuid-a", x9, Ppin, Some("0xaaa")),
                ProfileChoice::New,
            ),
            (
                "3: no serial, equal ratings",
                ident("uuid-b", x7, Fingerprint, Some("cppc:166,161")),
                ProfileChoice::Same(2),
            ),
            (
                "3: no id on either side",
                ident("uuid-c", x7, NoId, None),
                ProfileChoice::Same(3),
            ),
            (
                "4: serial differs",
                ident("uuid-a", x7, Ppin, Some("0xbbb")),
                ProfileChoice::NewCpu,
            ),
            (
                "5: ratings differ",
                ident("uuid-b", x7, Fingerprint, Some("cppc:161,166")),
                ProfileChoice::Undecided(2),
            ),
            (
                "5: serial vanished",
                ident("uuid-a", x7, Fingerprint, Some("cppc:166,161")),
                ProfileChoice::Undecided(1),
            ),
        ];
        for (what, current, want) in cases {
            assert_eq!(choose_profile(&current, profiles()), want, "{what}");
        }
        // A replaced CPU that later came back still finds its own profile first.
        let mut both = stored.to_vec();
        both.insert(0, (4, ident("uuid-a", x7, Ppin, Some("0xbbb"))));
        let back = ident("uuid-a", x7, Ppin, Some("0xaaa"));
        assert_eq!(
            choose_profile(&back, both.iter().map(|(k, p)| (*k, p))),
            ProfileChoice::Same(1)
        );
    }
}
