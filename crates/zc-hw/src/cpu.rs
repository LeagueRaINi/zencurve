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

/// `(family, model_lo, model_hi, codename)`, first match wins (upstream `_MODEL_TABLE`).
const MODEL_TABLE: &[(u32, u32, u32, Codename)] = &[
    (0x17, 0x31, 0x31, Codename::Zen2CastlePeak),
    (0x17, 0x00, 0xFF, Codename::Zen2Matisse),
    (0x19, 0x00, 0x0F, Codename::Zen3Chagall),
    (0x19, 0x10, 0x1F, Codename::Zen4StormPeak),
    (0x19, 0x20, 0x2F, Codename::Zen3Vermeer),
    (0x19, 0x40, 0x4F, Codename::Zen3Rembrandt),
    (0x19, 0x50, 0x5F, Codename::Zen3Cezanne),
    (0x19, 0x60, 0x6F, Codename::Zen4Raphael),
    (0x19, 0x74, 0x75, Codename::Zen4Phoenix),
    (0x19, 0x70, 0x7F, Codename::Zen4Phoenix2),
    (0x1A, 0x00, 0x0F, Codename::Zen5ShimadaPeak),
    (0x1A, 0x20, 0x2F, Codename::Zen5StrixPoint),
    (0x1A, 0x40, 0x4F, Codename::Zen5GraniteRidge),
    (0x1A, 0x60, 0x6F, Codename::Zen5StrixPoint),
    (0x1A, 0x70, 0x7F, Codename::Zen5StrixHalo),
];

impl Codename {
    /// Upstream `detect_generation`: the model table plus the name-based adjustments it
    /// cannot express (5800X3D shares Vermeer's block; Zen 5 Threadripper by name).
    pub fn detect(family: u32, model: u32, model_name: &str) -> Option<Codename> {
        let name = model_name.to_ascii_lowercase();
        if family == 0x1A && (name.contains("threadripper") || name.contains("shimada")) {
            return Some(Codename::Zen5ShimadaPeak);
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
    }

    #[test]
    fn zen2_has_no_co_generation() {
        assert_eq!(Codename::Zen2Matisse.generation(), None);
        assert_eq!(Codename::Zen4Raphael.generation(), Some(Generation::Zen4));
        assert_eq!(Codename::Zen3dWarhol.generation(), Some(Generation::Zen3));
    }
}
