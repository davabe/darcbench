# Static agent reproducibility across build paths

## Question and control

A signed run records the SHA-256 of the executable. Two independent build
directories on one x86-64 host produced different digests for the same tree.
The stripped binaries still contained absolute paths to registry sources
in Rust diagnostics. We expected a consistent source prefix to make the
executable independent of the workspace and registry directories.

Use Git tree `4bf6ff86cd0a18729cef200905f7c2a1fd5d8b83` and the following
dashboard inputs. These identify the experiment, which preceded the final
candidate package. Build the dashboard once with pnpm 11.20.0 and Node
24.20.0. Store the same three outputs under `apps/web/dist` in each checkout.

| File | SHA-256 |
|---|---|
| `index.html` | `99e5626ed17dd5ab4e37395ab84e11e292c7b7dcd3d820d7a6885c96564fae1f` |
| `assets/app.js` | `ea427fdf68329e6f3760b4150eb739c872ac2dffcb128579eb990b2125ea2007` |
| `assets/index.css` | `618f2d4db0f61825bd2bdbef6d4804ae9d680ed6972066132e78bca58e27b562` |

## Procedure

1. Prepare separate clean source directories, each with its own target
   directory. Prepare an alternate Cargo home with only a copy of the
   registry index and compressed crate cache. Make its absolute path a
   different length. Keep the same Rust 1.97.1 installation, target standard
   libraries and checksum-pinned Zig 0.16.0 archive.
2. Use the original `scripts/build-static.sh` with SHA-256
   `061ddd223bf1848dd71e59baeebc94397e20c89efd6281acba26eb5525877151`
   for the x86-64 control pair. Change only this file for the other four
   builds, to SHA-256
   `0050c0c3de3f74f3b89fb77d69f0d12489b2867574e8a0d8139c004955e1018b`.
   The other 336 input files matched by SHA-256.
3. In each directory set `CARGO_HOME` to one of the two absolute paths.
   Set `DARCBENCH_TOOLCHAIN_DIR` to the cache with the pinned archive.
   Run the command below with `TARGET` set to the corresponding musl
   triple. Compare each pair with `cmp` and count occurrences of the
   original directory prefixes in the bytes.

```bash
CARGO_BUILD_JOBS=4 CARGO_NET_OFFLINE=true scripts/build-static.sh --target "$TARGET"
sha256sum "target/$TARGET/release/darcbench"
```

## Observations

| Target and condition | Cargo home | Bytes | SHA-256 |
|---|---|---:|---|
| x86-64 original | Default | 11,729,448 | `3b44f24306b34e980c5d5bb0b77a2908aa00e6a942ee6a05dfeead82c3239d82` |
| x86-64 original | Alternate | 11,749,928 | `b324688ab915daf7169d6a4a9d57537d79ee81ba2329f4679337a4cd58b9209e` |
| x86-64 remapped | Both | 11,725,352 | `b44d47750f8cdd9c538132771fa5cc448ae71f899623b0516787b049ee8390e8` |
| arm64 remapped | Both | 10,180,568 | `2483cc5e970888b176c605ab8e1781eef198a30857e86c1e721e7c1c36fff446` |

Each original x86-64 binary contained 389 absolute paths. The remapped
binaries contained zero instances of the local home prefix and retained
389 and 386 relative registry locations respectively. Both remapped pairs
matched byte for byte. We did not run an original arm64 control pair.

The script uses [rustc path remapping](https://doc.rust-lang.org/rustc/remap-source-paths.html)
through [Cargo's encoded target flags](https://doc.rust-lang.org/cargo/reference/config.html#buildrustflags).
It rejects known local build prefixes in the output. The Zig shim also
drops the specific ignored linker request `-Wl,-O1`. To isolate this second
change, link a minimal Rust program with and without that argument under the
same shim. With `-C opt-level=3 -C codegen-units=1 -C strip=symbols -C panic=abort
-C lto=thin -C link-self-contained=no`, each target's two outputs matched and
the linker stopped emitting its deprecation warning.

This checks path dependence on one builder. Compiler, platform, toolchain
installation, dashboard, system environment and source version can still
affect the bytes. Recheck the actual packaged hashes on each release.
