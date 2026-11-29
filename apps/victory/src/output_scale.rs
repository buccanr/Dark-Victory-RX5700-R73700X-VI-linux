//! A smaller output and scene for the supported Series X retail image (the
//! game, 1.0.2.1): the title presents 3840x2160 on Series X, its scene drawn
//! at 2560x1440 (2/3) and scaled up by its own temporal pass. Two switches,
//! both off by default, patch the image before it is mapped:
//!
//! - `VICTORY_OUTPUT=1440p` (or `1080p`; `VICTORY_NATIVE_1440P=1` is 1440p):
//!   the SDR display mode, the scanout reservation and the Settings viewport
//!   load, so the title makes a 2560x1440 (1920x1080) output and no 4K pass.
//! - `VICTORY_RENDER_SCALE=<0.2..1>`: the temporal scene scale, the scene's
//!   fraction of the output (stock 2/3 of 3840x2160; with an output asked for,
//!   1 unless this says otherwise).
//!
//! Ported from DexNom/VIctory (`apps/victory/src/native_1440p.rs`,
//! GPL-3.0-or-later) and cyberclanker/victory-rhi (`render_scale.rs`: the
//! temporal scale field and its [0.2, 1] range), the Series X parts only.
//! Every field is checked against the stock bytes and the retail build hash
//! first: another build, or an image already patched there, is refused.
//!
//! shortcut: a 1920x1080 output is untried (the reference knows 1440p only);
//! the title's jitter phase count for its temporal pass is not touched (the
//! reference's division by zero was in FidelityFX's, which is not on this path).

use anyhow::{Context, Result, ensure};
use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
use victory_loader::PreparedImage;

const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const SDR_MODE: u32 = 0x0615_c100;
const STOCK_SDR_MODE: [u8; 16] = [0, 15, 0, 0, 112, 8, 0, 0, 60, 0, 0, 0, 1, 0, 0, 0];
const SCANOUT_RESERVATION: u32 = 0x0247_ad4a;
const TEMPORAL_SCALE: u32 = 0x028f_1e7e;
const UI_VIEWPORT_LOAD: u32 = 0x0580_48d4;
/// The stock output.
const STOCK_OUTPUT: (u32, u32) = (3840, 2160);

/// What was asked for: an output size (`None`: the title's 3840x2160) and the
/// scene's fraction of it (`None`: stock 2/3, or 1 with an output).
pub(super) struct Ask {
    pub output: Option<(u32, u32)>,
    pub scale: Option<f32>,
}

impl Ask {
    /// From the environment; `None` if neither is set. An unusable value is
    /// an error, not a silent stock run.
    pub fn from_env() -> Result<Option<Ask>> {
        let output = match std::env::var("VICTORY_OUTPUT").ok().as_deref().map(str::trim) {
            Some("1440p") => Some((2560, 1440)),
            Some("1080p") => Some((1920, 1080)),
            Some("") | None => (std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1")).then_some((2560, 1440)),
            Some(other) => anyhow::bail!("VICTORY_OUTPUT={other}: 1440p or 1080p is wanted"),
        };
        let scale = match std::env::var("VICTORY_RENDER_SCALE").ok() {
            None => None,
            Some(text) => match text.trim().parse::<f32>() {
                Ok(s) if (0.2..=1.0).contains(&s) => Some(s),
                _ => anyhow::bail!("VICTORY_RENDER_SCALE={text}: a factor from 0.2 to 1 is wanted"),
            },
        };
        Ok((output.is_some() || scale.is_some()).then_some(Ask { output, scale }))
    }

    /// The output size the title will make.
    pub fn output(&self) -> (u32, u32) {
        self.output.unwrap_or(STOCK_OUTPUT)
    }

    /// The scene's fraction of the output.
    pub fn scale(&self) -> f32 {
        self.scale.unwrap_or(if self.output.is_some() { 1.0 } else { 2.0 / 3.0 })
    }

    /// The scene's size.
    pub fn scene(&self) -> (u32, u32) {
        let (w, h) = self.output();
        let s = self.scale();
        ((w as f32 * s).round() as u32, (h as f32 * s).round() as u32)
    }

    /// A folder name for the patched copy, beside the stock one.
    pub fn folder(&self) -> String {
        let (w, h) = self.output();
        format!("images/out-{w}x{h}-scale-{:.3}", self.scale())
    }
}

/// Patches `image` as `ask` says. Nothing is written if a field differs.
pub(super) fn prepare(image: &mut PreparedImage, ask: &Ask) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the output and scene patches are only known for the retail build {RETAIL_BUILD}"
    );
    ensure!(*field::<16>(image, SDR_MODE)? == STOCK_SDR_MODE, "unexpected Series X SDR mode");
    ensure!(*field::<5>(image, SCANOUT_RESERVATION)? == [0xb9, 0, 0, 0, 4], "unexpected Series X scanout reservation");
    ensure!(
        *field::<4>(image, TEMPORAL_SCALE)? == (2.0f32 / 3.0).to_le_bytes(),
        "unexpected Series X temporal scene scale"
    );
    ensure!(
        *field::<8>(image, UI_VIEWPORT_LOAD)? == [0xc5, 0xfb, 0x10, 0x0d, 0x10, 0xf0, 0x13, 0x05],
        "unexpected Settings viewport size load"
    );

    if let Some((width, height)) = ask.output {
        // Two 64 KiB-aligned, tiled RGBA8 scanout buffers. The reservation is
        // rounded to 2 MiB, matching the title's allocation check.
        let texture = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width,
            height,
            depth_or_array: 1,
            mips: 1,
            format: 28,
            samples: 1,
            swizzle: Swizzle::SW_64KB_D_X,
        })
        .map_err(|error| anyhow::anyhow!("{width}x{height} scanout layout: {error:?}"))?;
        let pool_size =
            u32::try_from((texture.size.next_multiple_of(64 * 1024) * 2).next_multiple_of(2 << 20))?;
        let mode = field::<16>(image, SDR_MODE)?;
        mode[..4].copy_from_slice(&width.to_le_bytes());
        mode[4..8].copy_from_slice(&height.to_le_bytes());
        field::<5>(image, SCANOUT_RESERVATION)?[1..].copy_from_slice(&pool_size.to_le_bytes());
        // Settings lays out its preview panels with a viewport setter of its
        // own that loads the legacy UI size (3840x2160) even when a smaller UI
        // surface was made: it reads the selected SDR mode instead.
        let displacement = (SDR_MODE as i32) - (UI_VIEWPORT_LOAD as i32 + 8);
        field::<8>(image, UI_VIEWPORT_LOAD)?[4..].copy_from_slice(&displacement.to_le_bytes());
    }
    // The temporal scene scale, a fraction of the output, which the title
    // clamps to [0.2, 1] where it reads it.
    *field::<4>(image, TEMPORAL_SCALE)? = ask.scale().to_le_bytes();
    Ok(())
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("display profile field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete display profile field")?
        .try_into()
        .context("invalid display profile field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the retail executable named by `VICTORY_DISPLAY_PROFILE_TEST_IMAGE`
    /// (not part of the repository): the fields hold what each ask needs, and
    /// a second patch is refused; without it, nothing is checked.
    #[test]
    fn patches_the_retail_image() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for (output, scale) in [(Some((2560, 1440)), None), (Some((1920, 1080)), Some(0.5)), (None, Some(0.5))] {
            let ask = Ask { output, scale };
            let mut image = victory_loader::prepare(&bytes).unwrap();
            prepare(&mut image, &ask).unwrap();
            let mode = *field::<16>(&mut image, SDR_MODE).unwrap();
            let (w, h) = ask.output();
            if output.is_some() {
                assert_eq!(mode[..4], w.to_le_bytes());
                assert_eq!(mode[4..8], h.to_le_bytes());
                let load = *field::<8>(&mut image, UI_VIEWPORT_LOAD).unwrap();
                let disp = i32::from_le_bytes(load[4..].try_into().unwrap());
                assert_eq!(UI_VIEWPORT_LOAD.wrapping_add(8).wrapping_add_signed(disp), SDR_MODE);
            } else {
                assert_eq!(mode, STOCK_SDR_MODE);
            }
            let stored = f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap());
            assert_eq!((w as f32 * stored).round() as u32, ask.scene().0);
            assert!(prepare(&mut image, &ask).is_err());
        }
    }

    #[test]
    fn the_scene_follows_the_output() {
        let ask = Ask { output: Some((2560, 1440)), scale: Some(0.75) };
        assert_eq!(ask.scene(), (1920, 1080));
        assert_eq!(Ask { output: None, scale: None }.scene(), (2560, 1440));
        assert_eq!(Ask { output: Some((1920, 1080)), scale: None }.scene(), (1920, 1080));
    }
}
