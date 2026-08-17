# flake2buck

Feed it a nix flake output; it builds the flake with `nix`, walks the full
build-time derivation closure, and writes out a standalone buck2 project
with one target per derivation in that closure — wired together with
`deps` that mirror nix's own dependency graph.

Each generated target just symlinks to the (already-built) `/nix/store/...`
path, so `buck2 build` on a generated target is effectively instant; nix
did the actual building.

## Installing

```
nix profile install github:codegod100/flake2buck
```

or run it without installing:

```
nix run github:codegod100/flake2buck -- --flake .#hello --out ./buck-proj
```

`nix` is a runtime dependency of the package (flake2buck shells out to it),
so it's wired onto `PATH` automatically regardless of what's installed on
the host.

## Building the tool

```
cargo build --release
./target/release/flake2buck --help
```

or via the flake:

```
nix build
./result/bin/flake2buck --help
```

## Usage

```
flake2buck --flake .#hello --out ./buck-proj
cd buck-proj
buck2 build //:hello
```

- `--flake` can be repeated to bundle several flake outputs (even from
  different flakes) into one generated project; shared dependencies are
  deduplicated automatically since targets are keyed by store path.
- A bare flake ref with no `#attr` (e.g. `--flake .`) is treated as
  `#default`.
- `--out` is the directory to generate into; it's created if missing, and
  refused if it already exists and is non-empty (pass `--force` to
  overwrite).

## What gets generated

```
<out>/
  .buckconfig
  BUCK                      # one nix_alias per requested --flake, e.g. //:hello
  third_party/nix/
    defs.bzl                # the nix_store_path / nix_alias rule definitions
    BUCK                    # one nix_store_path target per store path in the closure
  flake2buck.lock.json      # what this was generated from, for reference
```

`nix_store_path` and `nix_alias` are small custom rules (not from the
buck2 prelude — the generated project has no prelude dependency at all).
`nix_store_path` runs `ln -sf <store path> $OUT` as its one action; buck2
tracks the symlink as the target's output. Because nix store paths are
content-addressed and immutable, this is about as hermetic as a "don't
rebuild it, just point at it" target can be.

## Scope: full build closure, not just flake.lock

This walks the *build* closure of the requested outputs — i.e.
`nix derivation show --recursive`'s `inputDrvs` graph — not just the
top-level `flake.lock` inputs. That means compilers, intermediate
bootstrap tools, and every transitive library show up as their own
targets, not just the packages your flake.nix directly names as inputs.

If an output further down the graph was substituted straight from a binary
cache (nix never had to fetch or build one of its own inputs to produce
it), that input's store path can appear in the closure without existing on
disk yet. flake2buck detects that after reading the graph and force-realizes
anything missing with `nix build` before generating targets, so every
target it writes is guaranteed buildable.

## Known limitations

- **Local execution only.** The generated `ln -sf` action reads an
  absolute host path (the nix store), which only works for buck2's local
  executor — it won't work against remote execution, since the nix store
  isn't shipped there. Fine for local dev builds; would need a real
  content-upload step (e.g. `nix copy` + `download_file`/`cas_artifact`)
  to work over RE.
- **Requires `nix` on `PATH`** with `nix-command` and `flakes` (flake2buck
  passes `--extra-experimental-features "nix-command flakes"` on every
  invocation itself, so your `nix.conf` doesn't need to enable them).
- Every output of a multi-output derivation (`out`, `dev`, `doc`, ...)
  becomes its own independent target with the same `deps`; there's no
  target that bundles all of them together.

## Regenerating

flake2buck is a pure function of the flake's current lock file: re-run it
with the same flags after `nix flake update` (or `--force` into the same
`--out`) to pick up a new closure. `flake2buck.lock.json` in the generated
project records the flake refs, resolved drv paths, and root aliases from
the last run.
