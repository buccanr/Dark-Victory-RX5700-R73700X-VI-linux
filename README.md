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

## Status (2 December 2026)

| | |
|---|---|
| Boot, menus, intro, prologue, open world | Runs under Proton Experimental; the whole intro plays through to the prison without a crash |
| Console profile | **Series S** (in a gamescope window); Series X also runs |
| Frame rate (Series S) | About **9–10 FPS** on average; **10–13 FPS** in cells and corridors, 15–16 in light cinematic scenes, **2–8 FPS** in crowded or heavy scenes (simplest character models shown while detail streams in) |
| Mesh-shader geometry | **Drawn** through the mesh expansion: ground, buildings, characters |
| Faces | **Partly drawn**: the close, detailed model of some characters loses its face skin (hair, eyes and teeth stay). Almost always after loading a save, sometimes in play. Under investigation, see below |
| Objects using per-corner attributes (lights, posters, signs, furniture) | **Drawn**: exact values with the DirectMesh driver (default here), a flat approximation with the stock driver |
| Series S stretched triangles | **Fixed**: the global-illumination probe tracer is skipped |
| RAM / VRAM | About 18–20 GB RAM; VRAM 6.3–7.6 GB of 7.8 GB |
| Ray tracing | Off by default; `VICTORY_BVH_BUILDER=1` emulates it (correct lighting, about 4 FPS) |
| FSR 4, frame generation | The title's FSR 4 runs on Series S; no frame generation |

`main` holds everything tested; experiments live on their own branches until a
test run passes.

## Faces: what is known (2 December 2026)

Some characters show only hair, eyes and teeth: the face skin is missing.
Turning off the mesh batching switch (`VICTORY_MESH_BATCH=0`, the default since
1 December) brought most faces back, but not all of them. Runs on 2 December
narrowed the rest down:

- **Not the cause**: the driver or barycentrics (same faces with the stock RADV
  and with DirectMesh), card buffers (`VICTORY_CARD_BUFFERS=0`), the texture
  budget (2800 MB with no texture refused: still missing).
- **Detail level**: a guard drawn whole from across a room lost his face as the
  player walked up to him, and others got theirs back while walking away. The
  close, detailed model is the one that loses it. Loading a save starts with the
  camera close to the characters, so faces are nearly always missing then, while
  a playthrough from the intro mostly keeps them.
- **The draw path**: dropping the title's compute passes one at a time while the
  game ran (`VICTORY_LIVE_COMPUTE=1`, below) showed that bodies, clothes and face
  skin are all drawn from the output of the pre-skinned meshlet cull
  (`CS_BatchCullPreSkinnedMeshlets`, `9f017d9011377efa`) through indirect mesh
  draws, while hair, eyes and teeth are drawn another way. Skinning is redone
  every frame. So the head pieces of the detailed model leave that cull, or the
  mesh expansion after it, empty or culled. That is the next thing to look at.

## Fixed on 1 December 2026

### Series S stretched triangles

On Series S, big stretched triangles flickered between floors and ceilings.
They come from the title's global-illumination screen-probe tracer,
`CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar`
(compute shader `f22a76fcb967ee59`). It walks the ray-tracing structures with
plain memory loads, and the console's structure builder is off by default
(`VICTORY_BVH_BUILDER`), so it walks structures that were never built.

- **Default fix**: skip that one pass (`f22a76fcb967ee59` in the file named by
  `VICTORY_MESH_SKIP_FILE`). The ambient stand-in (`VICTORY_AMBIENT`) gives the
  indirect light; shadows are softer, the frame rate is unchanged.
- **Emulated ray tracing instead**: `VICTORY_BVH_BUILDER=1` builds the structures.
  The lighting is the title's own, but the RX 5700 has no ray-tracing hardware:
  about 4 FPS. The builder itself costs only 6–8 ms of GPU a frame; the rest is
  the ray passes walking real structures.

### Objects with per-corner attributes

242 pixel shaders read the attribute values of a triangle's other corners
(`attributeAtVertex`), which needs host barycentrics that RADV on RDNA1 lacks;
their draws were dropped (ceiling lights, posters, books, boxes, signs, chairs).
`VICTORY_BARY_FLAT=1` gives them the provoking corner's value instead. Since
2 December the exact values come from the DirectMesh driver (below), which
exposes `VK_KHR_fragment_shader_barycentric` on Navi 10.

## Diagnostic switches

Off by default, in diagnostics builds:

- `VICTORY_MESH_SKIP_FILE=<file>` is read again every second while the title runs
  (16-digit shader hashes; matching expanded mesh draws and shaders that read
  memory by address are dropped), so draws can be bisected without reloading.
- `VICTORY_LIVE_COMPUTE=1` makes the same file drop the title's compute dispatches
  by shader hash too (how the face path above was found).
- `VICTORY_BVH_PROFILE=1` times the structure builder per stage (or every
  dispatch) once the live word `bvhprof` (`allprof`) is written to that file.
- `VICTORY_UPSCALER=6` runs Series S with the title's own temporal upscaler
  instead of FSR 4: no FPS gain, more grain.

## CPU side

The GPU is only 60–90% busy: the frame is bound by the thread that prepares
submissions and by the cost of each draw (`VICTORY_PHASES=1` splits the
submitting thread's frame into phases). What helped and is on by default:

- **More work on the card** (`VICTORY_CARD_BUFFERS_MB=896`, `_MIN_KB=1024`,
  `VICTORY_CARD_SMALL_MB=384`, `VICTORY_CARD_ROOM_FOR_BUFFERS=1`): CPU snapshots of
  GPU-written buffers fell from ~118 to ~24 MB a frame.
- **`VICTORY_LAND_ECHO=1`**: of ~30–37 MB landed back per frame, half was re-read
  at once by the refresh; the echo is no longer sent again.
- **`VICTORY_APU_ASYNC`**: the console audio decoder (Opus) runs on a worker
  instead of the busiest title thread: about +1 FPS.
- **From upstream Dark VIctory** (1 December): `VICTORY_OPEN_ONE_VIEW=0` (a write
  fault opens all views of a page at once), `VICTORY_AHEAD_SMALL=1` with
  `VICTORY_DROP_NOOP=1` (smaller write-watch asks, no-op refreshes dropped first)
  and `VICTORY_TEXTURE_SMOOTH=1` (kernel texture reads capped per frame). Together
  they cut the worst frames from about 600 ms to 200–370 ms.

## Reference machine

| Component | Tested configuration |
|---|---|
| OS | Fedora Linux 44, kernel 7.3 |
| Runtime | Proton Experimental with the patched wineserver below and vkd3d-proton master (71cae09 or later) |
| CPU | AMD Ryzen 7 3700X, 16 logical processors |
| GPU | AMD Radeon RX 5700, 8 GB, RDNA1, Resizable BAR on, 150 W power limit |
| Driver | Mesa 26.2.8 RADV for the system; the game uses the DirectMesh RADV build below |
| RAM | 32 GB (up to 24 GB for the game) |
| Output | 2560×1440 monitor |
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
  `VICTORY_MESH_EXPANSION=0` refuses mesh pipelines as before.
  `VICTORY_MESH_BATCH=1` (records at their own offsets, one UAV barrier) breaks
  faces and skin and must stay off.
- **Passed barycentrics** (`crates/victory-shader/src/emit/barygs.rs`, after
  [cyberclanker/victory-rhi](https://github.com/cyberclanker/victory-rhi) 30438d1):
  stock RADV on RDNA1 has no `VK_KHR_fragment_shader_barycentric`. When
  `OPTIONS3.BarycentricsSupported` is false (or `VICTORY_PASSED_BARY=1`), the
  expansion vertex shader or a geometry stage passes them in; `VICTORY_BARY_FLAT=1`
  approximates per-corner reads with the provoking vertex.
- **DirectMesh RADV for the game only** ([lonewolf0622/Mesh-Shaders-for-Rdna-1-](https://github.com/lonewolf0622/Mesh-Shaders-for-Rdna-1-),
  a patched Mesa 26.2.1): built apart and loaded only for the game with
  `VK_DRIVER_FILES=<build>/src/amd/vulkan/radeon_devenv_icd.x86_64.json`; the
  system driver is untouched. With `RADV_DIRECTMESH=0` it hides its mesh shaders
  and keeps real barycentrics: the 242 per-corner shaders get exact values
  (log: `host barycentrics ... supported=true passed=false`), with no FPS change
  and no hang. Its native mesh shaders (`RADV_DIRECTMESH` unset; `=1` also turns
  on emulated ray tracing on Navi 10) crash 15–35 s after loading: a host command
  list fails to close with `E_OUTOFMEMORY`, then the device is removed. So the
  mesh expansion stays.
- **Output and scene scale** (`apps/victory/src/output_scale.rs`, Series X only,
  off by default, after DexNom/VIctory and cyberclanker/victory-rhi): on Series X
  the title presents 3840×2160 with a 2560×1440 scene, whatever
  `VICTORY_DISPLAY_MODE` says. `VICTORY_OUTPUT=1440p` patches the output mode and
  `VICTORY_RENDER_SCALE=0.2..1` the temporal scene scale; 1440p at 0.6667 is used.
- **Screen-tile pass**: one title indirect pass (vertex shader `24abbd85477b8da6`)
  hangs the GPU (gfx ring timeout, sometimes a full GPU reset) when the world opens
  up past the beach; runs skip it with `VICTORY_SKIP_PIPELINES=24abbd85477b8da6`
  (diagnostics build).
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
```

Run it with Proton from a batch file (Proton gives console programs no terminal),
with `VICTORY_CACHE_DIR` and `VICTORY_DATA_DIR` set, Microsoft's
`d3dcompiler_47.dll` next to `victory.exe` (`WINEDLLOVERRIDES=d3dcompiler_47=n,b`;
Wine's own cannot compile the runtime's helper shaders), the settings below and:

```bat
victory.exe run "Z:\path\to\game_scarlett_master.exe" --execute --console series-s
```

On Series S, start Proton inside `gamescope -W 2560 -H 1440 --`.

### Settings used on the reference machine

Rendering:

| Setting | Value | Why |
|---|---|---|
| `VICTORY_MESH_EXPANSION_MB` | `64` | VRAM room |
| `VK_DRIVER_FILES` / `RADV_DIRECTMESH` | DirectMesh ICD / `0` | exact per-corner values |
| `VICTORY_MESH_BATCH` | `0` | batching breaks faces and skin |
| `VICTORY_BARY_FLAT` | `1` | with the stock driver only: draws the 242 per-corner pixel shaders |
| `VICTORY_SKIP_PIPELINES` | `24abbd85477b8da6` | avoids the screen-tile GPU hang |
| `VICTORY_AMBIENT` | `0.8` | indirect light stand-in |
| `VICTORY_MESH_SKIP_FILE` (Series S) | a file holding `f22a76fcb967ee59` | no stretched triangles |
| `VICTORY_OUTPUT` / `VICTORY_RENDER_SCALE` (Series X) | `1440p` / `0.6667` | no 4K pass |

Memory and VRAM:

| Setting | Value | Why |
|---|---|---|
| `VICTORY_INPLACE` | `0` | userptr imports are re-checked at every submission |
| `VICTORY_TEXTURE_ROOM_PERCENT` | `78` | keeps VRAM under 8 GB on a first visit to a scene |
| `VICTORY_TEXTURE_BUDGET_MB` | `1700`, Series S `2200` | room for textures; Series S has more VRAM to spare |
| `VICTORY_MEMORY_CARD_MB` | `512` | VRAM room |
| `VICTORY_CARD_BUFFERS_MB` / `_MIN_KB` | `896` / `1024` | compares on the card instead of CPU snapshots |
| `VICTORY_CARD_SMALL_MB` / `VICTORY_CARD_ROOM_FOR_BUFFERS` | `384` / `1` | same |

Submission and synchronization:

| Setting | Value |
|---|---|
| `VICTORY_OPEN_ONE_VIEW` | `0` |
| `VICTORY_AHEAD_SMALL` / `VICTORY_DROP_NOOP` | `1` / `1` |
| `VICTORY_TEXTURE_SMOOTH` | `1` |
| `VICTORY_APU_ASYNC` | `1` |
| `VICTORY_LAND_ECHO` / `VICTORY_LAND_THREADS` | `1` / `6` |
| `VICTORY_LATE_WAIT` / `VICTORY_ASYNC_PRESENT_COPY` | `3` / `1` |
| `VICTORY_RECORDED_BUFFERS` / `VICTORY_UAV_WRITE_PROOF` | `1` / `1` |
| `VICTORY_JOIN_PARTS` / `VICTORY_TEXTURE_STAGE_MS` | `4` / `16` |
| `VICTORY_PORT_DESCRIPTORS` / `_GUARD` / `_JOURNAL` / `_CONSTANTS` (Series S) | `1` |

The title's own graphics settings (`settings.xml` in the data directory) are at
the lowest preset, with ray-traced dynamic shadows, motion blur, particle and
tinted shadows, SSR water reflections and damage models off, `lodScale` 0.7 and
`grassLod` 0.5: steadier frame times and more objects within the VRAM budget.

Also set the kernel parameter `amdgpu.lockup_timeout=10000`, so that a GPU hang is
less likely to take the desktop down with it. Keep vkd3d breadcrumbs
(`VKD3D_CONFIG=breadcrumbs`) for short hang hunts: with them, RAM grows to 14–21 GB.

### Known limitations on Linux

- Some faces are missing (close, detailed models; nearly always after loading a
  save), see "Faces" above.
- Mouths do not move when characters talk (eyes do).
- Glass and other reflective objects can throw large yellow lens-flare glare in
  bright scenes (the prologue diner): too-bright highlights feed the bloom. It is
  there with the stock driver too, only stronger with exact per-corner values.
- With the stock driver, per-corner attribute reads are approximated flat: some
  surfaces can look blocky.
- The crowded prison hall drops to 6–8 FPS and heavy scenes to 2–4 FPS: the frame
  is bound by the cost of each draw on the CPU side.
- Textures can be missing or late: the VRAM caps that keep the card under 8 GB
  leave some title textures without room.
- The screen-tile pass is skipped, which may leave some effect undrawn.
- Ray tracing is off (no hardware for it on RDNA1); shadows are softer.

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
- **[lonewolf0622/Mesh-Shaders-for-Rdna-1-](https://github.com/lonewolf0622/Mesh-Shaders-for-Rdna-1-)**:
  the DirectMesh RADV patch that gives Navi 10 its barycentrics.
- **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**
  and **skornuta** (victory-memory-stack): allocator trimming and indirect merging.
- **[XCL](https://github.com/ivall/xcl)** was studied for platform behavior; no XCL
  code is included here.
- Dark fork maintenance and RX 6600/i7-14700KF tuning: **darksidexc**.
- Linux/Proton and RX 5700 work in this fork: **buccanr**.

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE). The repository asset policy
is documented in [docs/asset-policy.md](docs/asset-policy.md).
