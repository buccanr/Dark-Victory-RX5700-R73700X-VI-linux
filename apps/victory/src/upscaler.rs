//! The title's upscaler choice for the supported retail image (1.0.2.1):
//! on a Series S with FidelityFX's capability the title picks FSR 4 (type 7,
//! `amd_fidelityfx_upscaler_xbox.dll`), on a Series X its own temporal
//! upscaler (type 6). `VICTORY_UPSCALER=6` makes both functions that make
//! the choice return 6 (`mov eax, 6; ret`), so a Series S keeps its own
//! render profile with the title's own upscaler. Off by default; any other
//! value leaves the image as it is.
//!
//! From fxceless/victory-fork#798, as trustno1-coder/VIctory-NVIDIA carries it
//! (`crates/victory-game/src/lib.rs`: both sites; there FSR 4 through the
//! translator cost 28.5 vs 30.9 FPS and 88 vs 38 MB a frame copied up), and
//! Belobug-AMD's `VICTORY_UPSCALER` (first site only). Each site's first
//! bytes are checked, and the retail build hash, before anything is written.

use anyhow::{Context, Result, ensure};
use victory_loader::PreparedImage;

const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
/// `mov eax, 6; ret`.
const UPSCALER_6: [u8; 6] = [0xb8, 0x06, 0x00, 0x00, 0x00, 0xc3];
/// The two functions that choose: (rva, their first bytes).
const SITES: [(u32, [u8; 6]); 2] = [
    (0x007e_93f0, [0x48, 0x83, 0xec, 0x28, 0x80, 0x3d]),
    // The per-frame copy of the choice.
    (0x0540_0190, [0x48, 0x83, 0xec, 0x28, 0x48, 0x8b]),
];

/// Whether `VICTORY_UPSCALER=6` asks for the title's own upscaler.
pub(super) fn asked() -> bool {
    std::env::var("VICTORY_UPSCALER").is_ok_and(|v| v.trim() == "6")
}

/// Patches both choice sites to return 6.
pub(super) fn prepare(image: &mut PreparedImage) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the upscaler patch is only known for the retail build {RETAIL_BUILD}"
    );
    for (rva, stock) in SITES {
        let offset = image.info.rva_to_file_offset(rva).context("upscaler choice missing")? as usize;
        let bytes: &mut [u8; 6] = image
            .bytes
            .get_mut(offset..offset + 6)
            .context("incomplete upscaler choice")?
            .try_into()
            .context("invalid upscaler choice length")?;
        ensure!(*bytes == stock, "unexpected upscaler choice at {rva:#x}: {bytes:02x?}");
        *bytes = UPSCALER_6;
    }
    Ok(())
}
