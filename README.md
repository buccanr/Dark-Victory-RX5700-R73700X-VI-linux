# Dark VIctory for Linux: RX 5700 + Ryzen 7 3700X

**A Linux/Proton fork of [Dark VIctory](https://github.com/darksidexc/Dark-Victory-RX6600-I714700KF-VI)
for an AMD Radeon RX 5700 (RDNA1, 8 GB) and a Ryzen 7 3700X.**

VIctory is a compatibility layer that runs an Xbox Series title from files the
user supplies. Dark VIctory tunes it for mid-range AMD cards on Windows. This
fork runs it on Linux through Proton and targets a card the upstream work does
not cover: RDNA1 has **no mesh shaders**, **no shader barycentrics** and no
hardware ray tracing.

**This repository contains no game files, code, or assets.** You need your own
copy of the game. This project is not affiliated with or endorsed by the game's
developer or publisher.

## Goal

Render the whole scene on the RX 5700 within its **8 GB of VRAM**, with up to
**24 GB of system RAM** in use, and then make it fast enough to play.

The title draws much of its world geometry (the ground first of all) with mesh
shaders, which RDNA1 does not have. This fork runs each mesh program as a
compute pass that writes its triangles to a fixed buffer and draws them with an
ordinary vertex shader (the *mesh expansion*), so that geometry is drawn.

## Status (1 December 2026)

| | |
|---|---|
| Boot, menus, intro, prologue, open world | Runs under Proton Experimental |
| Console profile | **Series S** is now the main profile (in a gamescope window); Series X still runs |
| Frame rate | Series S: about **7–10 FPS** in the prison prologue. Series X: about 9–10 FPS in the prison, 5–9 FPS in the open world (1440p output, scene at 2/3 scale) |
| Mesh-shader geometry | **Drawn** through the mesh expansion: ground, buildings, characters |
| Series S stretched triangles | **Fixed** (1 December): the global-illumination probe tracer is dropped (see below) |
| Faces, some doors and hair | Partly missing: 252 pixel shaders read per-vertex attributes, which needs host barycentrics |
| RAM / VRAM | About 5 GB private bytes, steady; VRAM 7.2–7.4 GB of 7.8 GB; some textures stay missing under the caps |
| Ray tracing | Off by default; the console's structure builder runs with `VICTORY_BVH_BUILDER=1` (correct lighting, about 4 FPS on the RX 5700) |
| FSR 4, frame generation | The title's FSR 4 runs on Series S; frame generation is not used |

Branches: `main` holds everything tested (rendering work, CPU-side switches
from `cpu-work` and `draw-cost`, all off by default unless noted). Experiments
under test live on their own branches until a test run passes.

## Series S: the stretched triangles (1 December 2026)

On Series S only, big stretched triangles flickered between floors and ceilings.
They are not geometry: they come from the title's global-illumination screen-probe
tracer, `CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar`
(compute shader `f22a76fcb967ee59`). It walks the ray-tracing structures with
plain memory loads, and the console's structure builder is off by default
(`VICTORY_BVH_BUILDER`), so it walks structures that were never built and its
probes pick up garbage hits.

- **Default fix**: drop that one pass. Put `f22a76fcb967ee59` in a file and point
  `VICTORY_MESH_SKIP_FILE` at it. The ambient stand-in (`VICTORY_AMBIENT`) gives
  the indirect light; shadows are softer, the frame rate is unchanged.
- **Emulated ray tracing instead**: `VICTORY_BVH_BUILDER=1` builds the structures.
  The lighting is the title's own and correct, but the RX 5700 has no ray-tracing
  hardware: about 4 FPS instead of 7–8. The builder itself costs only 6–8 ms of GPU
  a frame; the rest is the ray passes walking real structures. A new light shows
  the triangles for one frame (its pages arrive a frame late).
  `VICTORY_BVH_EVERY=N` (builder one frame in N) does not work: part of the
  structures is rebuilt every frame.

How it was found, and tools that stay in the tree (all off by default, diagnostics):

- `VICTORY_MESH_SKIP_FILE=<file>`: 16-digit shader hashes, read again every
  second while the title runs; matching expanded mesh draws and shaders that read
  memory by address are dropped. The words `direct` / `indirect` drop all expanded
  mesh draws of that kind. This allowed bisecting without reloading: several
  skip sets crashed the cinematic-to-prison load when applied from the start.
- `VICTORY_CARD_SKIP_FILE=<file>` (title buffers kept off the card, by start
  address or `lo..hi`), `VICTORY_BY_ADDRESS=0` (no copies of memory read by
  address; this drops every draw that needs them).
- `VICTORY_BVH_MISS=1` (from ITzNomadic/VIctory: the BVH node test always
  misses; it did not help here because the tracer reads nodes with plain loads),
  `VICTORY_BVH_PROFILE=1` (GPU time per builder stage, enabled by the live word
  `bvhprof` once the game has loaded: timing it from the start hung the GPU).
- `VICTORY_MESH_COUNTS=1`: the mesh expansion honours the vertex and primitive
  counts each program asks for at run time (`GS_ALLOC_REQ`), as the console's
  hardware does. Correct, but it was not the cause.
- Ruled out on the way: mesh batching, barycentrics, the Series S-only `PORT_*`
  switches, the `--safe` profile, the title's FSR 4, the indirect argument path,
  and the write accounting of card copies.

Series S also uses `VICTORY_TEXTURE_BUDGET_MB=2200` here (fewer textures
refused for room at the same frame rate).

## Rendering work on RDNA1

- **Mesh expansion** (after [ITzNomadic/VIctory](https://github.com/ITzNomadic/VIctory)
  and [DanShag/deVIant](https://github.com/DanShag/deVIant)): each mesh program
  runs as a compute pass into one fixed expansion buffer
  (`VICTORY_MESH_EXPANSION_MB`, 64 here), then an ordinary instanced draw.
  `VICTORY_MESH_BATCH=1` gives each expanded draw its own records (+1 FPS).
- **Instance-blind indirect draws** draw one instance
  (`VICTORY_INSTANCE_BLIND`, `VICTORY_ONE_INSTANCE`). The title's screen-tile pass
  `24abbd85477b8da6` still hangs the RX 5700 and is skipped with
  `VICTORY_SKIP_PIPELINES`.
- **Barycentrics without host support** (after cyberclanker/victory-rhi 30438d1):
  detected from D3D12 options; pixel shaders read passed barycentrics written by
  the expansion's vertex shader or a generated geometry shader
  (`VICTORY_PASSED_BARY`). Shaders that read other corners' attributes
  (`attributeAtVertex`) are still refused (`VICTORY_BARY_FLAT=1` approximates
  them flat).
- **Output and scene scale** (`VICTORY_OUTPUT=1440p`, `VICTORY_RENDER_SCALE=0.6667`):
  the Series X 4K pass is skipped. `1080p` output crashes the title at start.
- VRAM caps that keep the card under its budget: `VICTORY_TEXTURE_ROOM_PERCENT=78`,
  `VICTORY_TEXTURE_BUDGET_MB=1700`, `VICTORY_MEMORY_CARD_MB=512`,
  `VICTORY_CARD_BUFFERS_MB=896` (see below).

## CPU-side findings

The GPU is only 60–90% busy: the frame is bound by the thread that prepares
submissions and by its waits. Measured with `VICTORY_PHASES=1` (exclusive
wall-clock phases of the submitting thread; all phases add up to the frame):

- One GPU-side "wait for a memory value" per frame used to drain every flight
  (~53 ms of ~110). The title waits on a 64-bit counter that only a later
  submission writes. `VICTORY_VALUE_HOLD` holds such a list instead of draining
  (works, but no FPS gain and a brief lighting glitch: off by default,
  `=1` turns it on).
- What remains is spread out: snapshots of GPU-written buffers (~11 ms),
  write-tracking bookkeeping (~11 ms), card planning (~11 ms), heap waits,
  pool joins, kernel write-watch asks (~5 ms).
- `VICTORY_FETCH_STAT=1`: of ~30–37 MB landed back per frame, half is re-read
  at once by the refresh (an echo); `VICTORY_LAND_ECHO=1` suppresses its
  re-send (on in the reference profile).
- `VICTORY_CARD_BUFFERS_MB=768` (was 512) moved more big compares onto the card:
  8–10 FPS instead of ~8.
- Tried without gain: `VICTORY_KEEP_SNAPSHOTS`, `VICTORY_WIDE_THREADS=6`,
  `VICTORY_RANGE_PROOFS`, `VICTORY_GUARDS_SHARED`, `VICTORY_GUARDS_SPLIT` (the
  guard lock is not the critical path), `VICTORY_CARD_AWAKE` (inflates GPU load
  to 99% without FPS change).
- **View scan prototype** (`native/victory_uffd/`, `VICTORY_VIEW_SCAN=1`, shadow
  mode only): a Wine unixlib that tracks writes to section views with Linux
  userfaultfd async write-protect and `PAGEMAP_SCAN`, instead of read-only guards
  and an exception handler. It loads under Proton and a standalone Proton test
  (`native/victory_uffd/test/`) shows every write is seen, but in the game the
  shadow comparison still disagrees with the guards. Parked.
- More card buffers (`VICTORY_CARD_BUFFERS_MB=896`, `_MIN_KB=1024`,
  `VICTORY_CARD_SMALL_MB=384`, `VICTORY_CARD_ROOM_FOR_BUFFERS=1`): CPU snapshots
  fell from ~118 to ~24 MB a frame.
- In the open world the title's render workers spend ~45% of their time in
  per-draw descriptor translation; `VICTORY_FIND_QUICK_KNOWN` and
  `VICTORY_TABLE_MEMO` (off) measured that, without an FPS change.
- The console audio decoder (Opus) ran inline on the busiest title thread;
  `VICTORY_APU_ASYNC` (now on by default, `=0` turns it off) decodes on a
  worker: about +1 FPS.
- From upstream Dark VIctory (1 December, off by default): `VICTORY_DROP_NOOP`
  (refresh spans that copy nothing are dropped before the write-watch ask),
  `VICTORY_AHEAD_SMALL` (merged asks capped at the gap), `VICTORY_TEXTURE_SMOOTH`
  (at most `VICTORY_TEXTURE_KERNEL_MB` of kernel texture reads a frame). Not yet
  measured here. `VICTORY_ASK_SKIP_REFUSED=1` skips the ~220 write-watch asks a
  frame the kernel refuses: safe, but they cost only ~12 µs each.
- `VICTORY_LAND_READ_ONLY=1|trip` (off; after liam-mcelhaney122/VIctory-Drumroll):
  GPU-written 64 KiB blocks the title has not touched for 30 frames stay on the
  card behind a no-access tripwire (all views of a page together), and come back
  on first touch. Safe in tests, 17 MB a frame not copied back, but no FPS gain:
  the copy-back runs beside the frame, not in it.
- Research notes behind these choices are kept outside the repository.

## Reference machine

| Component | Tested configuration |
|---|---|
| OS | Fedora Linux 44, kernel 7.3 |
| Runtime | Proton Experimental with the patched wineserver below and vkd3d-proton master (71cae09 or later) |
| CPU | AMD Ryzen 7 3700X, 16 logical processors |
| GPU | AMD Radeon RX 5700, 8 GB, RDNA1 (RADV), Resizable BAR on, 150 W power limit |
| RAM | 32 GB (up to 24 GB for the game) |
| Output | 2560×1440 monitor; the title presents 2560×1440 with `VICTORY_OUTPUT=1440p` |
| Console profile | Xbox Series S in a gamescope window (`gamescope -W 2560 -H 1440`, without `-f`; under bare sway it faulted the compositor). Series X also runs |

## Linux and RDNA1 changes

- **Mesh expansion** (`crates/victory-shader/src/emit/mesh_expand.rs`,
  `crates/victory-gpu/src/mesh_expansion.rs`), ported from
  [ITzNomadic/VIctory](https://github.com/ITzNomadic/VIctory) (from
  [DanShag/deVIant](https://github.com/DanShag/deVIant)). A mesh program is also
  translated as a compute program writing one fixed-size record per group, and a
  vertex shader pulls the triangle corners from that record. Records go to a ring
  of two buffers (`VICTORY_MESH_EXPANSION_MB`, default 128 MiB; 64 is used here).
  Indirect mesh draws go through a small pass that writes the dispatch and draw
  arguments. All 174 mesh programs of a run of the title expand.
  `VICTORY_MESH_EXPANSION=0` refuses mesh pipelines as before;
  `VICTORY_MESH_EXPANSION_SKIP=<hashes>` leaves chosen mesh shaders unexpanded.
  A first attempt in this fork, with scratch buffers per command list, was dropped
  because VRAM grew to about 17 GB.
- **`VICTORY_MESH_BATCH=1`** (off by default; relies on vkd3d-proton): each
  expanded draw's records get their own offset in the buffer, with one UAV barrier
  between pass and draw instead of a transition pair. With
  `VICTORY_MESH_BATCH_KB=1024` it gave about +1 FPS. Lists now also close the
  expansion buffers back to the common state.
- **Passed barycentrics** (`crates/victory-shader/src/emit/barygs.rs`, after
  [cyberclanker/victory-rhi](https://github.com/cyberclanker/victory-rhi) 30438d1):
  RADV on RDNA1 has no `VK_KHR_fragment_shader_barycentric`, and 205 pixel shaders
  read barycentrics. When `OPTIONS3.BarycentricsSupported` is false (or
  `VICTORY_PASSED_BARY=1`), the expansion vertex shader or a geometry stage passes
  them in. Shaders that read other corners' values (`attributeAtVertex`) are still
  refused; `VICTORY_BARY_FLAT=1` approximates them with the provoking vertex.
- **Output and scene scale** (`apps/victory/src/output_scale.rs`, Series X only,
  off by default, after DexNom/VIctory and cyberclanker/victory-rhi): on Series X
  the title presents 3840×2160 with a 2560×1440 scene, whatever
  `VICTORY_DISPLAY_MODE` says. `VICTORY_OUTPUT=1440p` patches the output mode and
  `VICTORY_RENDER_SCALE=0.2..1` the temporal scene scale. 1440p at 0.6667 was the
  best (8 FPS, steadier). `VICTORY_OUTPUT=1080p` makes the title crash at startup
  and is unusable.
- **Screen-tile pass**: one title indirect pass (vertex shader `24abbd85477b8da6`)
  hangs the GPU (gfx ring timeout, sometimes a full GPU reset) when the world opens
  up past the beach. Indirect draws whose vertex shader ignores the instance are
  now held to one instance (`VICTORY_INSTANCE_BLIND`, `VICTORY_ONE_INSTANCE`), but
  the hang remains, so runs skip that pass with
  `VICTORY_SKIP_PIPELINES=24abbd85477b8da6` (diagnostics build).
- **`VICTORY_ALLOCATOR_TRIM=1`** (off by default, from
  [trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)
  and skornuta/victory-memory-stack): renews old host command allocators and trims
  idle pools. Not needed so far.
- **`VICTORY_INDIRECT_MERGE=1`** (off by default, from VIctory-NVIDIA 28f6e25):
  joins back-to-back one-record indirect executions. This title records other calls
  between them, so none could join.
- **wineserver view tree** (`linux/wine/`): Wine's per-process view list is walked
  on every map and unmap, and VIctory keeps tens of thousands of views. The patch
  indexes them in a red-black tree. wineserver fell from 25% to 0.7% of samples,
  CPU preparation from 550–790 to 60–100 ms a frame, and the frame rate rose from
  1.1–1.5 to 1.5–2.3 FPS. `linux/wine/build-wineserver.sh` builds it from the Valve
  Wine tag of the installed Proton Experimental into a copy named
  "Proton - Experimental (victory)".
- **vkd3d-proton master**: the dxil-spirv in Proton Experimental's vkd3d-proton
  (30b0eb9) recurses forever on some of the expansion's compute shaders and kills
  the pipeline workers. vkd3d-proton 71cae09 fixes it; cross-build it and copy its
  DLLs into the patched Proton copy until Proton Experimental ships a newer one.
- **`VICTORY_INPLACE=0`**, not Dark VIctory's 2: on Linux each host-memory import
  is a userptr buffer the amdgpu driver re-checks at every submission (66% of CPU
  in `amdgpu_hmm_range_get_pages`). 0 took the intro from 0.3–0.7 to 1.1–1.5 FPS.
- `amdgpu.lockup_timeout=10000` on the kernel command line helps the card recover
  from long passes instead of resetting.

## Build and run on Linux

`victory.exe` is cross-built for Windows with
[cargo-xwin](https://github.com/rust-cross/cargo-xwin):

```sh
RUSTFLAGS="-C target-cpu=znver2" cargo xwin build --locked --release -p victory --features diagnostics --bins --target x86_64-pc-windows-msvc
linux/wine/build-wineserver.sh   # once per Proton Experimental update
native/victory_uffd/build.sh     # only for the VICTORY_VIEW_SCAN prototype
```

Run it with Proton from a batch file (Proton gives console programs no terminal),
with `VICTORY_CACHE_DIR` and `VICTORY_DATA_DIR` set, Microsoft's
`d3dcompiler_47.dll` next to `victory.exe` (`WINEDLLOVERRIDES=d3dcompiler_47=n,b`;
Wine's own cannot compile the runtime's helper shaders), the settings above and:

```bat
victory.exe run "Z:\path\to\game_scarlett_master.exe" --execute --console series-x
```

Settings used on the reference machine:

| Setting | Value | Why |
|---|---|---|
| `VICTORY_INPLACE` | `0` | userptr imports are re-checked at every submission |
| `VICTORY_OUTPUT` / `VICTORY_RENDER_SCALE` | `1440p` / `0.6667` | best frame rate and stability |
| `VICTORY_MESH_BATCH` / `VICTORY_MESH_BATCH_KB` | `1` / `1024` | fewer barrier pairs |
| `VICTORY_MESH_EXPANSION_MB` | `64` | VRAM room |
| `VICTORY_SKIP_PIPELINES` | `24abbd85477b8da6` | avoids the screen-tile GPU hang |
| `VICTORY_CARD_BUFFERS_MB` | `768` | halves the copy-back time (8–10 FPS) |
| `VICTORY_TEXTURE_ROOM_PERCENT` / `VICTORY_TEXTURE_BUDGET_MB` | `78` / `1700` | keeps VRAM under 8 GB on a first visit to a scene |
| `VICTORY_MEMORY_CARD_MB` | `512` | VRAM room |
| `VICTORY_MESH_SKIP_FILE` (Series S) | a file holding `f22a76fcb967ee59` | no stretched triangles (see above) |
| `VICTORY_TEXTURE_BUDGET_MB` (Series S) | `2200` | more textures, same frame rate |

`VICTORY_OUTPUT` / `VICTORY_RENDER_SCALE` are for the Series X profile only.

Also set the kernel parameter `amdgpu.lockup_timeout=10000`, so that a GPU hang is
less likely to take the desktop down with it. Keep vkd3d breadcrumbs
(`VKD3D_CONFIG=breadcrumbs`) for short hang hunts: with them, RAM grows to 14–21 GB.

### Known limitations on Linux

- Faces, some doors and hair are missing: about 220 pixel shaders read other
  corners' attributes, which the passed barycentrics do not cover yet.
- Textures can be missing or late: the VRAM caps that keep the card under 8 GB
  leave some title textures without room.
- The screen-tile pass is skipped, which may leave some effect undrawn.
- Frame rate is limited by CPU preparation and swings with the scene.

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
- **[ITzNomadic/VIctory](https://github.com/ITzNomadic/VIctory)** and
  **[DanShag/deVIant](https://github.com/DanShag/deVIant)**: the portable mesh
  expansion ported here, and the BVH miss switch.
- **[vktory6/VKtory](https://github.com/vktory6/VKtory)**: its notes on the
  ray-traced passes helped name the culprit.
- **[cyberclanker/victory-rhi](https://github.com/cyberclanker/victory-rhi)**:
  passed barycentrics and the render-scale patch.
- **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**
  and **skornuta** (victory-memory-stack): allocator trimming and indirect merging.
- **[XCL](https://github.com/ivall/xcl)** was studied for platform behavior; no XCL
  code is included here.
- Dark fork maintenance and RX 6600/i7-14700KF tuning: **darksidexc**.
- Linux/Proton and RX 5700 work in this fork: **buccanr**.

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE). The repository asset policy
is documented in [docs/asset-policy.md](docs/asset-policy.md).
