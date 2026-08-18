# flake2buck web

A small stdlib-only Python server (`server.py`) that puts a form in front
of the real pipeline:

```
flake2buck --flake <ref> --out <tmp> --force   # nix builds it, generates a buck2 project
buck2 build //:<alias> --show-full-output      # re-runs the build under buck2
```

...then `patchelf`s the result into a bundle that runs without Nix installed
on whatever machine downloads it, and tars that up.

## The download is a portable, patchelf'd bundle

A raw nix build output hardcodes an absolute `/nix/store/...` path as its
ELF interpreter (and usually its rpath too), so it only runs on a machine
that happens to have that exact store path -- not the general case for
someone downloading a tarball. `build_portable_bundle` in `server.py`
fixes that up before packaging:

1. Copies the built output's own tree (`bin/`, `share/`, ...) into a
   scratch bundle dir.
2. Walks the output's runtime closure (`nix-store -qR`) and indexes every
   shared-library-shaped file in it by basename, without copying anything
   yet.
3. Starting from the ELFs already in the bundle, resolves each one's
   actual `DT_NEEDED` entries (`patchelf --print-needed`) against that
   index, transitively, copying only the libraries actually referenced
   into one flat `lib/` dir -- not the whole closure (glibc alone carries
   ~200 locale/gconv modules nothing needs).
4. `patchelf --set-interpreter /lib64/ld-linux-x86-64.so.2` on every ELF
   that has an interpreter (i.e. is an executable, not a plain shared
   object), and `--set-rpath '$ORIGIN/...'` (pointing back at `lib/`) on
   all of them.

Best-effort throughout: a library patchelf can't resolve, or a file it
refuses to touch, is logged as a warning (`railway logs`) and skipped
rather than failing the whole build. Known gap: a script with a
`#!/nix/store/.../bin/perl`-style shebang isn't rewritten -- only ELF
binaries are patched.

Note this reconstructs the real `/nix/store/<hash>-<name>` path from the
buck2 output's basename rather than resolving a symlink -- buck2 here
*copies* its declared output rather than symlinking it (see
`nix-build.sh`'s `materialize_out` in the main README), so
`store_path.resolve()` has nothing to follow.

## The image is built by nix, not a Dockerfile

`flake.nix`'s `webImage` output (`pkgs.dockerTools.streamLayeredImage`)
assembles the whole container -- `nix` itself, `buck2`, the `flake2buck`
binary, and the web app -- as one reproducible derivation. There's no
Dockerfile and no imperative `RUN nix profile install ...` /
`pip install ...` step; everything the container needs is just a nix
input, resolved the normal way. `includeNixDB = true` handles registering
those store paths into a nix database baked into the image, which is what
lets the `nix` binary *inside* the container trust them (rather than
trying to refetch/rebuild its own runtime dependencies on first use).

Build + push + deploy:

```
nix build .#webImage -o result                    # -> a script that streams a docker-archive to stdout
GH_TOKEN=$(gh auth token)
nix run nixpkgs#skopeo -- copy \
  --dest-creds "codegod100:${GH_TOKEN}" \
  docker-archive:/dev/stdin \
  docker://ghcr.io/codegod100/flake2buck-web:latest \
  < <(./result)

railway service source connect --image ghcr.io/codegod100/flake2buck-web:latest --service flake2buck-web
railway service redeploy --service flake2buck-web --yes
```

The GHCR package needs to be public (or Railway needs pull credentials
for it) -- Package settings -> Change visibility, on the package's GitHub
page.

## Threat model — read before opening this up further

This executes arbitrary build code for whatever flake ref is submitted:
nix flake evaluation can fetch from arbitrary URLs, and derivation builders
are arbitrary shell scripts nix runs to produce the output. Two things
that would normally contain that:

- **Nix's build sandbox is off** (`sandbox = false`, set in `webImage`'s
  `extraCommands`). It needs mount/user namespaces an unprivileged
  container generally can't set up, so builds here run as a normal
  process in the container, not walled off from it.
- **There is no per-request isolation.** Every build shares the same
  container, filesystem, and `/nix/store`.

The only access control is `BUILD_TOKEN` (see below). Treat it like a
password to full code execution on this box, not a rate limit. If you
want to open this to people you don't fully trust, that needs real
per-build isolation (ephemeral containers/microVMs, resource + network
limits) before the token comes off.

## Config

- `BUILD_TOKEN` (required) — shared secret checked against the form's
  token field. If unset, the app refuses all builds. Set via
  `railway variable set BUILD_TOKEN --stdin --skip-deploys --service flake2buck-web`.
- `FLAKE2BUCK_TIMEOUT_S` / `BUCK2_TIMEOUT_S` (optional, default 900) —
  per-step subprocess timeout.
- `PORT` — set by Railway at runtime; `server.py` reads it directly.

Only one build runs at a time (`threading.Semaphore(1)` in `server.py`)
— this is a single small container, not a build farm.

## Sizing

Even a small package's *build closure* (not just its own output) can be
several GB once nix walks the full `inputDrvs` graph flake2buck uses --
plan disk accordingly, or expect large/uncached flakes to fail with "No
space left on device" partway through `buck2 build`.

## Local dev

```
nix develop   # from the repo root; gives you cargo, buck2, nix
cargo build --release
BUILD_TOKEN=dev PATH="$PWD/target/release:$PATH" python3 web/server.py
```

(needs a bare `python3` on `PATH` — nixpkgs' `python312`/`python3` works;
no pip packages required, `server.py` is stdlib only.)
