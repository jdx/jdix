# GPU drivers for nixpkgs programs on other Linux hosts

Status: approved by the maintainer on 2026-12-23 and implemented for Mesa in
`crates/jdix/src/app/gpu.rs`.

nixpkgs programs look for GPU drivers in `/run/opengl-driver`, which only NixOS
provides. On other hosts, OpenGL and Vulkan programs started by `jdix run`, `x` or
`dev` find no driver ([nixpkgs#9415](https://github.com/NixOS/nixpkgs/issues/9415)).

## Proposal

Add an opt-in `--gpu` flag to `jdix run`, `jdix x` and `jdix dev`. It downloads Mesa
from the same nixpkgs as the program and points the program at it.

```sh
jdix run --gpu nixpkgs#alacritty
jdix dev --gpu
```

`JDIX_GPU=1`, or `gpu = true` in the user's own `config.toml`, turns it on for every
command. A project's `jdix.toml` cannot.

## What the tests showed

Run on 2026-12-23 with nixpkgs `23bf3288d87f` (Mesa 26.3.2) and an AMD Radeon iGPU.
Programs ran in containers without network, as an ordinary user.

| Question | Result |
|---|---|
| Does a host with its own Mesa work already? | No. On Ubuntu 26.04 with Mesa 26.2.4, EGL, GLX and Vulkan fail as they do on a bare Debian. |
| Do nixpkgs EGL, GBM and Vulkan reach the GPU with nixpkgs Mesa? | Yes: OpenGL 4.6 on radeonsi, and RADV. |
| Does nixpkgs GLX reach the GPU? | Yes, through Xwayland. |
| Do the variables from the original report break host programs? | Yes. With them, Ubuntu's own `eglinfo` fails completely. |
| Does listing the host's drivers after the nixpkgs ones fix that? | Yes. Ubuntu's `eglinfo` works on the GPU again, GBM included. |
| Can Mesa come from another nixpkgs? | Not a newer one. A nixos-24.05 program fails with current Mesa and works with its own Mesa 24.0.7. |

Mesa is a 245 MB download, about 225 MB of it new for a typical graphical program, and
1.1 GB unpacked.

## Decisions

### Opt-in, not automatic

jdix could turn this on when a program's closure contains `libglvnd` or
`vulkan-loader`. But `ffmpeg` contains both, so a command-line video conversion would
download 225 MB more. It would also change what existing 1.x commands do and could make
an offline command fail. `jdix doctor` mentions `--gpu` when the host has a GPU and no
`/run/opengl-driver`, and the FAQ covers the error messages.

### Mesa from the same nixpkgs

- Use the flake's locked input named `nixpkgs`, after `--override-input`.
- Without that input, use the flake's own `mesa` package. This covers nixpkgs itself.
- Otherwise stop before the program starts.
- `jdix x` with several packages uses the first one's nixpkgs, and warns if they differ.

Mesa only ever comes from a signed binary cache. If the cache doesn't have it, the
command stops before the program starts, rather than building LLVM and Mesa locally.

jdix writes a small flake to its cache directory. Its lock holds only that nixpkgs, and
its only package is `mesa`. Fetched inputs, saved evaluations and signature checks then
work as for any local flake, so later runs don't evaluate nixpkgs a second time.
Only the user's configured caches are used, not those a project was granted.

Inputs of that nixpkgs keep following each other in this lock. The other inputs of the
project are not in it. An input of nixpkgs that follows one of them gets the same pin,
which must be what the flake with that input declares. Otherwise the command stops.

### Variables

| Variable | Value | For |
|---|---|---|
| `__EGL_VENDOR_LIBRARY_FILENAMES` | nixpkgs Mesa's file, then the host's | EGL |
| `GBM_BACKENDS_PATH` | nixpkgs Mesa's `lib/gbm`, then the host's | GBM |
| `VK_ADD_DRIVER_FILES` | nixpkgs Mesa's driver files | Vulkan; the loader still reads the host's |
| `LD_LIBRARY_PATH` | current value, then a directory holding only `libGLX_mesa.so.0` | GLX, which has no variable of its own |
| `LIBGL_DRIVERS_PATH` | nixpkgs Mesa's `lib/dri`, then the host's | Only a Mesa without `libgallium-*.so`, such as 24.0 |

`LD_LIBRARY_PATH` reaches every program, so its directory holds one link and not
all of Mesa. If the user or the dev shell already set one of the other variables, jdix
leaves it alone and says so.

### NVIDIA

Left out of the first version. NVIDIA's libraries must match the host's kernel module
exactly, and there is no NVIDIA hardware here to test on. When the proprietary module is
loaded, `--gpu` warns that it supplies only Mesa, so programs use another GPU or render
in software. The open `nouveau` driver goes through Mesa and gets no warning.

### Trust

These variables make programs load code, so `env_code.rs` lists them.

- jdix computes the values itself, and only for a command the user started with the
  option on.
- A project cannot turn it on, because the project also chooses which nixpkgs, and so
  which `mesa`, would be loaded.
- `jdix env`, mise activation and the `jdix nix` shim never set them.
- Without a yes to the project, `jdix x` leaves out the project's own values for them,
  so they do not take Mesa's place. `GBM_BACKENDS_PATH` was missing from `env_code.rs`
  and is listed there now.
- With `strict-trust`, a local project's Mesa needs a yes to its exact store paths.

### Other hosts

If `/run/opengl-driver` exists, as on NixOS, `--gpu` changes nothing. On macOS the flag
is an error and the setting is ignored.

## Known limits

- Programs that a `--gpu` command starts inherit the variables. On a host whose glibc is
  as new as nixpkgs', the host's own GLX programs use nixpkgs Mesa. This worked on Fedora
  and Arch. On an older glibc they fall back through `libGLX_indirect.so.0`, which Ubuntu
  has and Fedora does not, so GLX programs on an older Fedora may fail.
- On a host with its own Mesa, `vulkaninfo` lists each GPU twice.
- Video decoding (VA-API, VDPAU), OpenCL and CUDA are not covered.

## Alternative: `/run/opengl-driver`

Creating that path also worked for EGL, GLX and Vulkan, needed no variables and left
Ubuntu's programs untouched. It needs root, and one Mesa would serve every nixpkgs
revision, which fails for programs older than that Mesa. It could be a later opt-in
beside `jdix store setup`, for people who want a permanent setup.

## Tests

- Unit tests build the variables from a fake Mesa and a fake host tree: with and without
  host drivers, variables already set, old and new Mesa layouts, and `/run/opengl-driver`.
- Unit tests detect NVIDIA from fake `/proc` and `/sys` trees.
- CLI tests use a synthetic flake whose `mesa` is a few text files. They check what the
  started program sees, that nothing changes without the option, that a project file
  cannot set it, and that a Mesa missing from the cache stops the command.
- By hand on the AMD GPU: EGL, GBM, Vulkan, and GLX through an X server with GPU access.

The code stays private to the CLI, so no published crate gains an API to keep. Using it
from mise would be a later change.
