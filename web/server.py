"""flake2buck web builder.

Accepts a nix flake output ref, runs the real pipeline
(`flake2buck` -> `buck2 build`) against it, and streams back the built
artifact as a .tar.gz.

Stdlib only, deliberately -- no FastAPI/Jinja2/etc. This runs inside a
Nix-built image (see flake.nix's `webImage`), so every extra Python
dependency is one more nixpkgs derivation that might need a from-source
build. Standard library only needs the interpreter itself, which is
always cached.

Gated behind a shared secret (BUILD_TOKEN env var) -- this executes
arbitrary build code for whatever flake ref is submitted, so it is not
meant to be exposed without one. See web/README.md for the threat model.
"""

import html
import json
import os
import secrets
import shutil
import stat
import subprocess
import tarfile
import tempfile
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs

APP_DIR = Path(__file__).parent
TEMPLATE = (APP_DIR / "templates" / "index.html").read_text()

BUILD_TOKEN = os.environ.get("BUILD_TOKEN", "")
FLAKE2BUCK_TIMEOUT_S = int(os.environ.get("FLAKE2BUCK_TIMEOUT_S", "900"))
BUCK2_TIMEOUT_S = int(os.environ.get("BUCK2_TIMEOUT_S", "900"))
MAX_FLAKE_REF_LEN = 300
PORT = int(os.environ.get("PORT", "8080"))

# Only one build runs at a time. This is a single small container, not a
# build farm -- this is a resource guard, not the security boundary (the
# token is).
build_semaphore = threading.Semaphore(1)

WORK_ROOT = Path(tempfile.gettempdir()) / "flake2buck-web"
WORK_ROOT.mkdir(parents=True, exist_ok=True)


def render(*, error: str = "", log: str = "", flake_ref: str = "", token: str = "") -> bytes:
    extra = ""
    if error:
        extra = f'<div class="error"><strong>{html.escape(error)}</strong>'
        if log:
            extra += f'<pre class="log">{html.escape(log)}</pre>'
        extra += "</div>"
    page = TEMPLATE
    page = page.replace("{{flake_ref}}", html.escape(flake_ref))
    page = page.replace("{{token}}", html.escape(token))
    page = page.replace("{{extra}}", extra)
    return page.encode()


def run_step(cmd: list[str], cwd: Path, timeout: int) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)


# nix binaries hardcode an absolute /nix/store path as their ELF
# interpreter (and usually an rpath pointing at their exact dependency
# store paths too), so a plain tar of a store path only runs on a machine
# that happens to have that same store. This makes the download portable
# instead: copy the output + the shared libraries it actually needs out
# of the closure into one directory, then patchelf every ELF in it to
# point at a standard system interpreter and a relative ($ORIGIN) rpath.
# Best-effort -- scripts with a nix-store shebang (e.g. `#!/nix/store/...
# /bin/perl`) aren't touched, and any file patchelf chokes on is skipped
# rather than failing the whole build.
STANDARD_INTERPRETER = "/lib64/ld-linux-x86-64.so.2"


def _find_elf_files(root: Path):
    for dirpath, _dirnames, filenames in os.walk(root):
        for fn in filenames:
            p = Path(dirpath) / fn
            if p.is_symlink() or not p.is_file():
                continue
            try:
                with open(p, "rb") as f:
                    if f.read(4) == b"\x7fELF":
                        yield p
            except OSError:
                continue


def _make_writable(root: Path):
    for dirpath, dirnames, filenames in os.walk(root):
        for name in dirnames + filenames:
            p = Path(dirpath) / name
            if p.is_symlink():
                continue
            try:
                st = p.lstat()
                os.chmod(p, st.st_mode | stat.S_IWUSR)
            except OSError:
                pass


def _needed_sonames(elf: Path) -> list[str]:
    r = subprocess.run(["patchelf", "--print-needed", str(elf)], capture_output=True, text=True)
    if r.returncode != 0:
        return []
    return [line.strip() for line in r.stdout.splitlines() if line.strip()]


def build_portable_bundle(store_path: Path, bundle_dir: Path, warnings: list[str]) -> Path:
    bundle_dir.mkdir(parents=True, exist_ok=True)
    lib_dir = bundle_dir / "lib"
    lib_dir.mkdir(exist_ok=True)

    # The requested output's own tree (bin/, share/, ...) goes straight
    # into the bundle root.
    if store_path.is_dir():
        for child in store_path.iterdir():
            dest = bundle_dir / child.name
            if child.is_dir():
                shutil.copytree(child, dest, symlinks=False, dirs_exist_ok=True)
            else:
                shutil.copy2(child, dest)
    else:
        shutil.copy2(store_path, bundle_dir / store_path.name)
    _make_writable(bundle_dir)

    # buck2 materializes its declared output as a real *copy* of the nix
    # store path, not a symlink (see nix-build.sh's materialize_out in
    # this repo), so store_path.resolve() has nothing to follow back to
    # /nix/store. Reconstruct the real path from the basename instead --
    # every generated target is named 1:1 after its store path's
    # <hash>-<name> -- so the runtime closure (for shared libraries this
    # output needs) can still be queried.
    real_store_path = Path("/nix/store") / store_path.name
    soname_index: dict[str, Path] = {}
    if not real_store_path.exists():
        warnings.append(f"couldn't find the real nix store path for {store_path} (looked for {real_store_path}); skipping runtime library resolution")
    else:
        # Index every shared-library-shaped file anywhere in the runtime
        # closure by its basename, without copying anything yet -- most of
        # a typical closure (glibc's locale/gconv modules and the like) is
        # never actually named in this output's DT_NEEDED graph.
        closure = subprocess.run(["nix-store", "-qR", str(real_store_path)], capture_output=True, text=True, timeout=120)
        if closure.returncode == 0:
            for line in closure.stdout.splitlines():
                dep = Path(line.strip())
                if not dep.is_dir():
                    continue
                for dirpath, _dirnames, filenames in os.walk(dep):
                    for fn in filenames:
                        if ".so" not in fn:
                            continue
                        p = Path(dirpath) / fn
                        if p.is_symlink() or not p.is_file():
                            continue
                        soname_index.setdefault(fn, p)
        else:
            warnings.append(f"nix-store -qR failed: {closure.stderr.strip()}")

    # Walk outward from every ELF already in the bundle, pulling in only
    # the shared libraries actually named in a DT_NEEDED entry -- and
    # whatever *those* need in turn -- rather than the whole closure.
    resolved: set[str] = set()
    queue = list(_find_elf_files(bundle_dir))
    while queue:
        elf = queue.pop()
        for soname in _needed_sonames(elf):
            if soname in resolved:
                continue
            resolved.add(soname)
            src = soname_index.get(soname)
            if src is None:
                warnings.append(f"couldn't find {soname} (needed by {elf}) anywhere in the closure")
                continue
            dst = lib_dir / soname
            try:
                shutil.copy2(src, dst)
                queue.append(dst)
            except OSError as e:
                warnings.append(f"couldn't copy {src}: {e}")
    _make_writable(bundle_dir)

    for elf in _find_elf_files(bundle_dir):
        rel = os.path.relpath(lib_dir, elf.parent)
        interp = subprocess.run(["patchelf", "--print-interpreter", str(elf)], capture_output=True, text=True)
        if interp.returncode == 0:
            r = subprocess.run(["patchelf", "--set-interpreter", STANDARD_INTERPRETER, str(elf)], capture_output=True, text=True)
            if r.returncode != 0:
                warnings.append(f"set-interpreter failed on {elf}: {r.stderr.strip()}")
        r = subprocess.run(["patchelf", "--force-rpath", "--set-rpath", f"$ORIGIN/{rel}", str(elf)], capture_output=True, text=True)
        if r.returncode != 0:
            warnings.append(f"set-rpath failed on {elf}: {r.stderr.strip()}")

    return bundle_dir


class Handler(BaseHTTPRequestHandler):
    server_version = "flake2buck-web/1.0"

    def log_message(self, fmt, *args):  # quieter default logging
        print("%s - %s" % (self.address_string(), fmt % args))

    def _send_html(self, body: bytes, status: int = 200):
        self.send_response(status)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/health":
            body = b'{"ok": true}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if self.path == "/":
            self._send_html(render())
            return
        self._send_html(b"not found", status=404)

    def do_POST(self):
        if self.path != "/build":
            self._send_html(b"not found", status=404)
            return

        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length).decode("utf-8", errors="replace")
        fields = parse_qs(body)
        flake_ref = fields.get("flake_ref", [""])[0].strip()
        token = fields.get("token", [""])[0]

        if not BUILD_TOKEN:
            self._send_html(render(error="Server has no BUILD_TOKEN configured; refusing all builds.", flake_ref=flake_ref))
            return
        if not secrets.compare_digest(token, BUILD_TOKEN):
            self._send_html(render(error="Wrong token.", flake_ref=flake_ref))
            return
        if not flake_ref:
            self._send_html(render(error="Give me a flake output, e.g. github:NixOS/nixpkgs#hello", token=token))
            return
        if len(flake_ref) > MAX_FLAKE_REF_LEN:
            self._send_html(render(error="That flake ref is suspiciously long.", token=token))
            return

        if not build_semaphore.acquire(blocking=False):
            self._send_html(render(error="Another build is already running on this box; try again shortly.", flake_ref=flake_ref, token=token))
            return
        try:
            self.do_build(flake_ref, token)
        finally:
            build_semaphore.release()

    def do_build(self, flake_ref: str, token: str):
        job_id = uuid.uuid4().hex[:12]
        job_dir = WORK_ROOT / job_id
        out_dir = job_dir / "out"
        job_dir.mkdir(parents=True)
        try:
            self._do_build(flake_ref, token, job_dir, out_dir)
        finally:
            shutil.rmtree(job_dir, ignore_errors=True)

    def _do_build(self, flake_ref: str, token: str, job_dir: Path, out_dir: Path):
        # 1. flake2buck: resolves + builds the flake output with nix, then
        #    generates a buck2 project pointing at the resulting store paths.
        try:
            f2b = run_step(
                ["flake2buck", "--flake", flake_ref, "--out", str(out_dir), "--force"],
                job_dir,
                FLAKE2BUCK_TIMEOUT_S,
            )
        except subprocess.TimeoutExpired:
            self._send_html(render(error=f"flake2buck timed out after {FLAKE2BUCK_TIMEOUT_S}s.", flake_ref=flake_ref, token=token))
            return

        if f2b.returncode != 0:
            self._send_html(render(error="flake2buck failed.", log=(f2b.stdout + f2b.stderr)[-8000:], flake_ref=flake_ref, token=token))
            return

        lock_path = out_dir / "flake2buck.lock.json"
        try:
            lock = json.loads(lock_path.read_text())
            alias = lock["roots"][0]["alias"]
        except Exception:
            self._send_html(render(error="flake2buck succeeded but I couldn't read the generated lock file.", log=(f2b.stdout + f2b.stderr)[-8000:], flake_ref=flake_ref, token=token))
            return

        # 2. buck2 build: instant in practice, since the generated target is
        #    just a symlink to the store path nix already built above.
        try:
            b2 = run_step(["buck2", "build", f"//:{alias}", "--show-full-output"], out_dir, BUCK2_TIMEOUT_S)
        except subprocess.TimeoutExpired:
            self._send_html(render(error=f"buck2 build timed out after {BUCK2_TIMEOUT_S}s.", flake_ref=flake_ref, token=token))
            return

        if b2.returncode != 0:
            self._send_html(render(error="buck2 build failed.", log=(b2.stdout + b2.stderr)[-8000:], flake_ref=flake_ref, token=token))
            return

        # buck2 prefixes the target label with its cell name (e.g.
        # "root//:cowsay"), so match on the ":<alias>" suffix rather than
        # the exact label.
        artifact_path = None
        for line in b2.stdout.splitlines():
            parts = line.strip().split(" ", 1)
            if len(parts) == 2 and parts[0].endswith(f":{alias}"):
                artifact_path = Path(parts[1])
                break

        if artifact_path is None or not artifact_path.exists():
            self._send_html(render(error="buck2 build succeeded but I couldn't find its output path.", log=(b2.stdout + b2.stderr)[-8000:], flake_ref=flake_ref, token=token))
            return

        # 3. patchelf the (already-built) store path into a bundle that
        #    runs without a nix store on the machine that downloads it,
        #    then package that up.
        warnings: list[str] = []
        try:
            bundle_dir = build_portable_bundle(artifact_path, job_dir / "bundle", warnings)
        except Exception as e:
            self._send_html(render(error=f"Build succeeded but patchelf'ing it into a portable bundle failed: {e}", flake_ref=flake_ref, token=token))
            return
        for w in warnings:
            print(f"[{job_dir.name}] {w}", flush=True)

        tar_path = job_dir / f"{alias}.tar.gz"
        try:
            with tarfile.open(tar_path, "w:gz") as tar:
                tar.add(bundle_dir, arcname=alias, recursive=True)
        except Exception as e:
            self._send_html(render(error=f"Build succeeded but packaging the artifact failed: {e}", flake_ref=flake_ref, token=token))
            return

        size = tar_path.stat().st_size
        self.send_response(200)
        self.send_header("Content-Type", "application/gzip")
        self.send_header("Content-Disposition", f'attachment; filename="{alias}.tar.gz"')
        self.send_header("Content-Length", str(size))
        self.end_headers()
        with open(tar_path, "rb") as f:
            shutil.copyfileobj(f, self.wfile)


def main():
    server = ThreadingHTTPServer(("0.0.0.0", PORT), Handler)
    print(f"flake2buck-web listening on 0.0.0.0:{PORT}")
    server.serve_forever()


if __name__ == "__main__":
    main()
