// Ported from linux-corecycler src/corecycler/smu/commands.py (GPL-3.0-or-later).
//! CPU codename routing by CPUID family/model (upstream `_MODEL_TABLE` + `detect_generation`).
//!
//! Lives here rather than in zc-smu because topology discovery needs the generation and
//! zc-smu depends on zc-hw; zc-smu keys its command tables on [`Codename`].

use zc_core::Generation;

/// AMD dies the SMU layer knows. An unmatched family/model is `None` from [`Codename::detect`]
/// (fail closed: a future die must not inherit a neighbour's SMU commands).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Codename {
    /// 3000 desktop (family 0x17), no Curve Optimizer. The whole family shares it.
    Zen2Matisse,
    /// 3000 Threadripper (family 0x17 model 0x31), no Curve Optimizer.
    Zen2CastlePeak,
    /// 5000 desktop (family 0x19 model 0x20-0x2F).
    Zen3Vermeer,
    /// 5000 Threadripper / Milan (family 0x19 model 0x00-0x0F), Vermeer SMU.
    Zen3Chagall,
    /// 5000 APU (family 0x19 model 0x50-0x5F).
    Zen3Cezanne,
    /// 6000 APU (family 0x19 model 0x40-0x4F), Phoenix-class CO commands.
    Zen3Rembrandt,
    /// 5800X3D (Vermeer model block + "X3D" in the name).
    Zen3dWarhol,
    /// 7000 desktop + Dragon Range (family 0x19 model 0x60-0x6F).
    Zen4Raphael,
    /// 7040/8040 APU (family 0x19 model 0x74 Phoenix, 0x75 Hawk Point).
    Zen4Phoenix,
    /// Small heterogeneous APU (family 0x19 model 0x70-0x7F otherwise): Phoenix2, Hawk Point 2.
    Zen4Phoenix2,
    /// Zen 4 Threadripper (family 0x19 model 0x10-0x1F).
    Zen4StormPeak,
    /// 9000 desktop + Fire Range (family 0x1A model 0x40-0x4F).
    Zen5GraniteRidge,
    /// Ryzen AI APU (family 0x1A model 0x20-0x2F, Krackan 0x60-0x6F).
    Zen5StrixPoint,
    /// Ryzen AI Max APU (family 0x1A model 0x70-0x7F).
    Zen5StrixHalo,
    /// Zen 5 Threadripper (family 0x1A model 0x00-0x0F).
    Zen5ShimadaPeak,
}

/// `(family, model_lo, model_hi, codename)`, first match wins.
///
/// Unlike upstream's 16-model blocks, the CO dies list only model ids known from a source,
/// because the blocks are shared with server and future dies that must be refused (Milan
/// 0x19/0x01, Genoa 0x19/0x11, Turin 0x1A/0x02, Zen 6 Threadripper 0x1A/0xA8):
/// - ryzen_smu `smu_resolve_cpu_class` (amkillam rev d2983668300dd2a598e5a7dc40e71ce0678cc270,
///   <https://github.com/amkillam/ryzen_smu/blob/d2983668300dd2a598e5a7dc40e71ce0678cc270/smu.c>):
///   Chagall 0x08, Storm Peak 0x18, Vermeer 0x20/0x21, Rembrandt 0x40/0x44, Cezanne 0x50,
///   Raphael 0x61, Phoenix 0x74, Hawk Point 0x75, Strix Point 0x24/0x60, Granite Ridge 0x44,
///   Strix Halo 0x70;
/// - upstream's InstLatx64 CPUID dumps (smu/commands.py): Shimada Peak 0x08 (B00F81),
///   Phoenix2 0x78, Hawk Point 2 0x7C, Krackan 0x68.
///
/// Zen 2 (no Curve Optimizer, refused by zc-smu anyway) keeps the whole family.
const MODEL_TABLE: &[(u32, u32, u32, Codename)] = &[
    (0x17, 0x31, 0x31, Codename::Zen2CastlePeak),
    (0x17, 0x00, 0xFF, Codename::Zen2Matisse),
    (0x19, 0x08, 0x08, Codename::Zen3Chagall),
    (0x19, 0x18, 0x18, Codename::Zen4StormPeak),
    (0x19, 0x20, 0x21, Codename::Zen3Vermeer),
    (0x19, 0x40, 0x40, Codename::Zen3Rembrandt),
    (0x19, 0x44, 0x44, Codename::Zen3Rembrandt),
    (0x19, 0x50, 0x50, Codename::Zen3Cezanne),
    (0x19, 0x61, 0x61, Codename::Zen4Raphael),
    (0x19, 0x74, 0x75, Codename::Zen4Phoenix),
    (0x19, 0x78, 0x78, Codename::Zen4Phoenix2),
    (0x19, 0x7C, 0x7C, Codename::Zen4Phoenix2),
    (0x1A, 0x08, 0x08, Codename::Zen5ShimadaPeak),
    (0x1A, 0x24, 0x24, Codename::Zen5StrixPoint),
    (0x1A, 0x44, 0x44, Codename::Zen5GraniteRidge),
    (0x1A, 0x60, 0x60, Codename::Zen5StrixPoint),
    (0x1A, 0x68, 0x68, Codename::Zen5StrixPoint),
    (0x1A, 0x70, 0x70, Codename::Zen5StrixHalo),
];

impl Codename {
    /// Upstream `detect_generation` with fail-closed routing: the model table, EPYC refused
    /// by name (EPYC 4004 shares Raphael's model id but is a server part), and the 5800X3D
    /// split from Vermeer by name.
    pub fn detect(family: u32, model: u32, model_name: &str) -> Option<Codename> {
        let name = model_name.to_ascii_lowercase();
        if name.contains("epyc") {
            return None;
        }
        let found = MODEL_TABLE
            .iter()
            .find(|(fam, lo, hi, _)| family == *fam && (*lo..=*hi).contains(&model))
            .map(|&(_, _, _, c)| c)?;
        if found == Codename::Zen3Vermeer && name.contains("x3d") {
            return Some(Codename::Zen3dWarhol);
        }
        Some(found)
    }

    /// The Curve Optimizer generation; `None` for Zen 2 (no CO).
    pub fn generation(self) -> Option<Generation> {
        match self {
            Codename::Zen2Matisse | Codename::Zen2CastlePeak => None,
            Codename::Zen3Vermeer
            | Codename::Zen3Chagall
            | Codename::Zen3Cezanne
            | Codename::Zen3Rembrandt
            | Codename::Zen3dWarhol => Some(Generation::Zen3),
            Codename::Zen4Raphael
            | Codename::Zen4Phoenix
            | Codename::Zen4Phoenix2
            | Codename::Zen4StormPeak => Some(Generation::Zen4),
            Codename::Zen5GraniteRidge
            | Codename::Zen5StrixPoint
            | Codename::Zen5StrixHalo
            | Codename::Zen5ShimadaPeak => Some(Generation::Zen5),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codename::Zen2Matisse => "Matisse",
            Codename::Zen2CastlePeak => "Castle Peak",
            Codename::Zen3Vermeer => "Vermeer",
            Codename::Zen3Chagall => "Chagall",
            Codename::Zen3Cezanne => "Cezanne",
            Codename::Zen3Rembrandt => "Rembrandt",
            Codename::Zen3dWarhol => "Warhol",
            Codename::Zen4Raphael => "Raphael",
            Codename::Zen4Phoenix => "Phoenix",
            Codename::Zen4Phoenix2 => "Phoenix2",
            Codename::Zen4StormPeak => "Storm Peak",
            Codename::Zen5GraniteRidge => "Granite Ridge",
            Codename::Zen5StrixPoint => "Strix Point",
            Codename::Zen5StrixHalo => "Strix Halo",
            Codename::Zen5ShimadaPeak => "Shimada Peak",
        }
    }
}

impl std::fmt::Display for Codename {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_known_dies() {
        let cases = [
            (
                0x19,
                0x61,
                "AMD Ryzen 7 7700X 8-Core Processor",
                Some(Codename::Zen4Raphael),
            ),
            (
                0x19,
                0x21,
                "AMD Ryzen 9 5950X 16-Core Processor",
                Some(Codename::Zen3Vermeer),
            ),
            (
                0x19,
                0x21,
                "AMD Ryzen 7 5800X3D 8-Core Processor",
                Some(Codename::Zen3dWarhol),
            ),
            (0x19, 0x50, "AMD Ryzen 7 5700G", Some(Codename::Zen3Cezanne)),
            (0x19, 0x74, "AMD Ryzen 7 7840U", Some(Codename::Zen4Phoenix)),
            (
                0x19,
                0x78,
                "AMD Ryzen 5 7540U",
                Some(Codename::Zen4Phoenix2),
            ),
            (
                0x19,
                0x18,
                "AMD Ryzen Threadripper 7980X",
                Some(Codename::Zen4StormPeak),
            ),
            (
                0x1A,
                0x44,
                "AMD Ryzen 9 9950X3D 16-Core Processor",
                Some(Codename::Zen5GraniteRidge),
            ),
            (
                0x1A,
                0x24,
                "AMD Ryzen AI 9 HX 370",
                Some(Codename::Zen5StrixPoint),
            ),
            (
                0x1A,
                0x60,
                "AMD Ryzen AI 7 350",
                Some(Codename::Zen5StrixPoint),
            ),
            (
                0x1A,
                0x70,
                "AMD Ryzen AI Max+ 395",
                Some(Codename::Zen5StrixHalo),
            ),
            (
                0x1A,
                0x08,
                "AMD Ryzen Threadripper 9980X",
                Some(Codename::Zen5ShimadaPeak),
            ),
            (0x17, 0x71, "AMD Ryzen 7 3700X", Some(Codename::Zen2Matisse)),
            (
                0x17,
                0x31,
                "AMD Ryzen Threadripper 3970X",
                Some(Codename::Zen2CastlePeak),
            ),
        ];
        for (fam, model, name, want) in cases {
            assert_eq!(Codename::detect(fam, model, name), want, "{name}");
        }
    }

    #[test]
    fn unknown_dies_fail_closed() {
        // Zen 6 sightings sit at family 0x1A model 0x80+; Intel is family 6.
        assert_eq!(Codename::detect(0x1A, 0x80, "AMD Ryzen next"), None);
        assert_eq!(Codename::detect(0x19, 0x30, "AMD gap block"), None);
        assert_eq!(
            Codename::detect(6, 0x97, "12th Gen Intel(R) Core(TM) i9-12900K"),
            None
        );
        // A Threadripper name does not route an unknown model (Zen 6 Threadripper 0x1A/0xA8).
        assert_eq!(
            Codename::detect(0x1A, 0xA8, "AMD Ryzen Threadripper PRO 9995WX next"),
            None
        );
        // Server dies sharing a CO die's model block (Turin, Genoa, Milan; engineering-sample
        // names, so only the model table can refuse them), and EPYC by name.
        for (fam, model) in [(0x1A, 0x02), (0x19, 0x11), (0x19, 0x01)] {
            assert_eq!(
                Codename::detect(fam, model, "AMD Eng Sample: 100-000000894-04"),
                None
            );
        }
        assert_eq!(
            Codename::detect(0x19, 0x61, "AMD EPYC 4564P 16-Core Processor"),
            None
        );
    }
}
