# Dark VIctory for Linux: RX 5700 + Ryzen 7 3700X

**A Linux/Proton fork of [Dark VIctory](https://github.com/darksidexc/Dark-Victory-RX6600-I714700KF-VI)
for an AMD Radeon RX 5700 (RDNA1, 8 GB) and a Ryzen 7 3700X.**

VIctory is a compatibility layer that runs an Xbox Series title from files the
user supplies. Dark VIctory tunes it for mid-range AMD cards on Windows. This
fork runs it on Linux through Proton and targets a card the upstream work does
not cover: RDNA1 has **no mesh shaders** and no hardware ray tracing.

**This repository contains no game files, code, or assets.** You need your own
copy of the game. This project is not affiliated with or endorsed by the game's
developer or publisher.

## Goal

Render the whole scene on the RX 5700 within its **8 GB of VRAM**, with up to
**24 GB of system RAM** in use.

The title draws much of its world geometry (the ground first of all) with mesh
shaders. RDNA1 has none, so those draws and their indirect dispatches are dropped
today and the ground is missing. Restoring them means running each mesh program
as a compute pass that writes its triangles to a buffer and drawing them with an
ordinary vertex shader, in a fixed amount of VRAM.

## Status (November 2026)

| | |
|---|---|
| Boot, menus, intro | Runs under Proton Experimental |
| Frame rate | 1.5–2.3 FPS in the intro (Series X profile, 1080p) |
| Mesh-shader geometry | **Missing**: those pipelines are refused on RDNA1 |
| Ray tracing, FSR 4, frame generation | Off (not supported on RDNA1) |

Mesh-shader emulation work:

- A first attempt in this fork (compute pass + vertex pull, scratch buffers per
  command list) was dropped: VRAM grew to about 17 GB against the 8 GB budget.
- Now under evaluation: the portable mesh expansion of
  [ITzNomadic/VIctory](https://github.com/ITzNomadic/VIctory) (from
  [DanShag/deVIant](https://github.com/DanShag/deVIant)). It uses one fixed
  128 MiB expansion buffer shared by all command lists, places indirect work in
  it on the GPU and draws many mesh draws behind one barrier pair. Under Proton
  its pipeline workers currently die from runaway recursion; that is being
  traced before any of it is ported here.

## Reference machine

| Component | Tested configuration |
|---|---|
| OS | Fedora Linux 44, kernel 7.3 |
| Runtime | Proton Experimental with the patched wineserver below |
| CPU | AMD Ryzen 7 3700X, 16 logical processors |
| GPU | AMD Radeon RX 5700, 8 GB, RDNA1 (RADV) |
| RAM | 32 GB (up to 24 GB for the game) |
| Output | 1920×1080 |
| Console profile | Xbox Series X (Series S gives a black picture: the title loads its own Xbox upscaler) |

## Linux changes

- **wineserver view tree** (`linux/wine/`): Wine's per-process view list is walked
  on every map and unmap, and VIctory keeps tens of thousands of views. The patch
  indexes them in a red-black tree. wineserver fell from 25% to 0.7% of samples,
  CPU preparation from 550–790 to 60–100 ms a frame, and the frame rate rose from
  1.1–1.5 to 1.5–2.3 FPS. `linux/wine/build-wineserver.sh` builds it from the Valve
  Wine tag of the installed Proton Experimental into a copy named
  "Proton - Experimental (victory)".
- **`VICTORY_INPLACE=0`**, not Dark VIctory's 2: on Linux each host-memory import
  is a userptr buffer the amdgpu driver re-checks at every submission (66% of CPU
  in `amdgpu_hmm_range_get_pages`). 0 took the intro from 0.3–0.7 to 1.1–1.5 FPS.
- **Series X profile and 1080p display mode**, without FidelityFX.

## Build and run on Linux

`victory.exe` is cross-built for Windows with
[cargo-xwin](https://github.com/rust-cross/cargo-xwin):

```sh
cargo xwin build --locked --release -p victory --features diagnostics --bins --target x86_64-pc-windows-msvc
linux/wine/build-wineserver.sh   # once per Proton Experimental update
```

Run it with Proton from a batch file (Proton gives console programs no terminal),
with `VICTORY_CACHE_DIR` and `VICTORY_DATA_DIR` set, Microsoft's
`d3dcompiler_47.dll` next to `victory.exe` (`WINEDLLOVERRIDES=d3dcompiler_47=n,b`;
Wine's own cannot compile the runtime's helper shaders), `VICTORY_INPLACE=0` and:

```bat
victory.exe run "Z:\path\to\game_scarlett_master.exe" --execute --console series-x
```

## Upstream Dark VIctory (Windows, RX 6600)

The sections below are Dark VIctory's own notes for its Windows reference machine.

### Does it run?

Yes, through the prologue and into the playable map. The default Series S profile
was stable at **20–30 FPS with FidelityFX frame generation** in tested open-world
stretches on the RX 6600 reference machine below. Those stretches rendered about
10–15 native FPS and generated about 10–15 additional FPS.

All performance numbers here are self-reported measurements from one machine.
They are not guarantees for other scenes, drivers, or systems.

### Verified reference machine

| Component | Tested configuration |
|---|---|
| OS | Windows 11 x64 |
| CPU | Intel Core i7-14700KF, 28 logical processors |
| GPU | AMD Radeon RX 6600, 8 GB, RDNA2 |
| RAM | 23.76 GB available to Windows |
| Output | 1920×1080, Full HD |
| Console profile | Xbox Series S |
| Ray tracing | Off by default |

### Current milestone

The November 28, 2026 open-world playtest used the Series S profile at
1920×1080 borderless, Ultra Low graphics, FSR 4 Quality, frame generation and
shader warm-up. Streaming and scene complexity still affect frame rate.

| Metric | Result in tested gameplay stretches |
|---|---:|
| Native frame rate | About 10–15 FPS |
| Generated frame rate | About 10–15 FPS |
| Combined frame rate | **20–30 FPS** |

Historical milestone-15 measurements from the final map segment:

| Metric | Result |
|---|---:|
| Frame rate | **9.5–10.7 FPS**, normally near 10 |
| CPU preparation | About 75 ms per frame |
| Buffer refresh checks | About 8,000–10,000 per frame |
| Worst descriptor synchronization stall | About 163 ms in one observed window |
| GPU-to-CPU readback/change traffic | About 50–53 MiB per frame |
| Private memory | About 19.5 GiB |
| Resident memory | About 15 GiB |
| Lowest Windows commit headroom during loading | About 224 MiB |
| VRAM headroom near the measured limit | About 200 MiB |

The next validation target is:

- Average native frame rate of at least **20 FPS**.
- 95% of native frames at or below **55 ms**.
- No crash during loading and at least 15 minutes in the map, including streaming.
- Better Windows commit headroom than milestone-15.
- Recorded RAM and VRAM peaks during loading.

### What Dark VIctory changes

The Dark fork keeps the upstream VIctory foundation and adds focused work on:

- Bounded freshness proofs for repeated buffer-refresh checks.
- Tracked 4 KiB descriptor synchronization with a full-scan fallback.
- Async-compatible D3D12 pass timestamps for render, copy, compare, and readback.
- Live render-target/depth dimension logging, separate from swap-chain size.
- Smaller known-size host-copy windows for root constant-buffer views.
- Snapshot and host-window memory diagnostics.
- Experimental upload-pool growth controls adapted from the Cool Fox fork.
- Full HD output/fullscreen support and reproducible run-local save profiles.

See [docs/findings.md](docs/findings.md) and the source comments for the detailed
implementation and the meaning of each `VICTORY_...` switch.

### Requirements

- Windows 10/11 x64.
- CPU with AVX2.
- Direct3D 12 GPU with shader model 6.6 and mesh shaders.
- Rust toolchain pinned by `rust-toolchain.toml`.
- MSVC build tools and Windows SDK.
- Your own dump of the title and its archives.
- 24 GB RAM was used for the RX 6600 baseline; **32 GB is recommended** for
  additional headroom during streaming and loading.

### Build and run

```powershell
git clone https://github.com/darksidexc/Dark-Victory-RX6600-I714700KF-VI.git
cd Dark-Victory-RX6600-I714700KF-VI
copy victory.example.toml victory.toml
# Edit victory.toml and set game_dir, cache_dir, and data_dir for your machine.

cargo build --locked --profile diag -p victory --features diagnostics --target-dir target/series-s-coherence
.\scripts\play.ps1 -Exe '<path-to-your-title-executable>' -SettingsFile '<path-to-session-settings.xml>'
```

The Series S performance profile defaults to Full HD borderless,
shader warm-up, Stage 3 submission, in-place buffers, recorded buffer
dependencies, texture prefetch and partial texture uploads. It uses FSR 4 and
frame generation when the signed AMD SDK 2.4 is available. Pass the session's
settings XML under the configured `data_dir` with `-SettingsFile` to apply Ultra
Low graphics and FSR Quality. Pass `-FidelityFxDir <path-to-signedbin>` to select your SDK
installation.
`-Native` selects the original path, `-NoFrameGeneration` keeps
FidelityFX upscaling active, and `-Windowed` opens a window up to 1600×900.
See [the FidelityFX setup](docs/fidelityfx.md).

For the Dark Full HD/fullscreen profile:

```powershell
.\scripts\play.ps1 -Exe '<path-to-your-title-executable>' -Fullscreen
```

Use `scripts\play.ps1 -Safe` when diagnosing a new problem. Ray tracing is opt-in
with `-RayTracing`; the validated Dark baseline keeps it off.

Before the first run, shader and pipeline preparation can be done ahead of time:

```powershell
.\target\series-s-coherence\diag\victory.exe shaders '<path-to-shader-archives>'
.\target\series-s-coherence\diag\victory.exe warm --used
```

Upstream command reference:
[docs/README-fxceless.md](docs/README-fxceless.md).

### Known limitations

- The translation layer remains memory-heavy; 24 GB is enough for the measured
  baseline but leaves limited commit headroom during loading.
- Heavy scenes and streaming can still reduce frame rate well below the target.
- Some outdoor geometry and streamed textures can flicker or appear late.
- Indoor areas can be too dark without the optional ray-tracing path.
- A new driver or build can stutter while pipelines are created.
- Full HD scene-buffer dimensions are logged because output size alone does not
  prove every internal 3D pass is rendering at 1920×1080.

## Credits

Dark VIctory is a tree of other people's work with more on top. Upstream history
and authorship remain acknowledged.

- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and contributors:
  loader, runtime services, Direct3D 12 back end, and shader recompiler.
- **[avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX)**:
  the high-performance AMD fork this tree builds on.
- **[fxceless/victory-fork](https://github.com/fxceless/victory-fork)** and its
  contributors.
- **[DexNom/VIctory](https://github.com/DexNom/VIctory)**: ray-tracing fixes,
  cube gradients, and sparse textures.
- **[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)**:
  ambient light, pipeline workers, and work by romainhedouin.
- **[FQY55kai/ZJOU-VICTORY](https://github.com/FQY55kai/ZJOU-VICTORY)**.
- **[myokex/victory-amd](https://github.com/myokex/victory-amd)**: page-view guards
  and title-memory reads, with Spexivus, joroyt, tightfall, and Joshua Odom.
- **Geckomacabre** and **cxy0072019-sketch**: texture read-back.
- **[codec-d/cool_fox](https://github.com/codec-d/cool_fox)**: upload-pool growth
  and memory-admission work adapted for the Dark experiments.
- **[XCL](https://github.com/ivall/xcl)** was studied for platform behavior; no XCL
  code is included here.
- Dark fork maintenance and RX 6600/i7-14700KF tuning: **darksidexc**.
- Linux/Proton and RX 5700 work in this fork: **buccanr**.

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE). The repository asset policy
is documented in [docs/asset-policy.md](docs/asset-policy.md).
