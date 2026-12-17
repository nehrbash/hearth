#!/bin/sh
# Click-to-first-presented latency of the Tailscale and audio popouts, split
# into Guile module load, renderer cold start and end-to-end, on the real
# `hearth panel NAME` spawn path. Runs only inside the nested test compositor.
#
# Usage: tests/bench-panel-open.sh [--runs N]      (default 15, minimum 10)
#
# HEARTH_BIN          hearth binary (default: Home's)
# HEARTH_SCHEME_PATH  Scheme modules (default: scheme/ exported from git HEAD)
# BENCH_PANELS        space-separated panel names (default "tailscale audio")
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
runs=15
if [ "${1:-}" = --runs ]; then runs=${2:?--runs needs a count}; shift 2; fi
if [ "${1:-}" = --inner ]; then inner=1; shift; else inner=0; fi
[ "$runs" -ge 10 ] || { echo "need at least 10 runs" >&2; exit 64; }

if [ "$inner" -eq 0 ]; then
  exec "$root/tests/nested-hyprland.sh" "$0" --runs "$runs" --inner
fi

: "${HYPRLAND_INSTANCE_SIGNATURE:?run through tests/nested-hyprland.sh}"
export HEARTH_BIN=${HEARTH_BIN:-$HOME/.guix-home/profile/bin/hearth}
export BENCH_PANELS=${BENCH_PANELS:-tailscale audio}
export BENCH_RUNS=$runs
output=$(hyprctl monitors -j | python3 -I -c 'import json,sys; print(json.load(sys.stdin)[0]["name"])')
export BENCH_OUTPUT=$output

compiled=$(mktemp -d /tmp/hearth-bench-XXXXXX)
trap 'rm -rf -- "$compiled"' EXIT
export BENCH_COMPILED=$compiled
# HEAD's modules, so a half-edited working tree cannot skew or break the run.
if [ -z "${HEARTH_SCHEME_PATH:-}" ]; then
  git -C "$root" archive HEAD scheme | tar -x -C "$compiled"
  HEARTH_SCHEME_PATH=$compiled/scheme
fi
export HEARTH_SCHEME_PATH
# An empty cache keeps Guile's ccache from silently compiling the "uncompiled"
# runs; every module is compiled explicitly into the temp dir.
export XDG_CACHE_HOME=$compiled/cache
mkdir -p "$XDG_CACHE_HOME"
for source in "$HEARTH_SCHEME_PATH"/*.scm; do
  name=$(basename "$source" .scm)
  guild compile -L "$HEARTH_SCHEME_PATH" -o "$compiled/$name.go" "$source" >/dev/null 2>&1 ||
    echo "bench: could not compile $name" >&2
done
rm -rf "$XDG_CACHE_HOME/guile"

exec python3 -I - <<'PY'
import json, os, signal, socket, statistics, subprocess, sys, time

runs = int(os.environ["BENCH_RUNS"])
hearth = os.environ["HEARTH_BIN"]
scheme = os.environ["HEARTH_SCHEME_PATH"]
compiled = os.environ["BENCH_COMPILED"]
output = os.environ["BENCH_OUTPUT"]
panels = os.environ["BENCH_PANELS"].split()
runtime = os.environ["XDG_RUNTIME_DIR"]
control = os.path.join(runtime, "hearth", "panel", "control.sock")

OWN = {"tailscale": "(tailscale-ui)", "audio": "(audio-ui)"}


def pct(values, p):
    ordered = sorted(values)
    k = (len(ordered) - 1) * p
    lo, hi = int(k), min(int(k) + 1, len(ordered) - 1)
    return ordered[lo] + (ordered[hi] - ordered[lo]) * (k - lo)


def row(label, values):
    return f"{label:<44} p50 {pct(values, .5):8.1f}  p99 {pct(values, .99):8.1f}  min {min(values):8.1f}  max {max(values):8.1f}  n={len(values)}"


def status(path):
    try:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(1)
            s.connect(path)
            s.sendall(b'{"command":"status"}\n')
            data = b""
            while not data.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                data += chunk
            return json.loads(data)
    except (OSError, ValueError):
        return None


def stop(proc):
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        proc.wait(5)
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)
        proc.wait()


def until_presented(argv, env, sock, ready, timeout=20):
    t0 = time.perf_counter()
    proc = subprocess.Popen(argv, env=env, start_new_session=True,
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL)
    try:
        while time.perf_counter() - t0 < timeout:
            if proc.poll() is not None:
                raise SystemExit(f"{argv[:3]} exited early ({proc.returncode})")
            report = status(sock) if os.path.exists(sock) else None
            if report and ready(report):
                return (time.perf_counter() - t0) * 1000
            time.sleep(0.001)
        raise SystemExit(f"{argv[:3]} not presented within {timeout}s")
    finally:
        stop(proc)


def guile_run(args, env_extra=None):
    env = dict(os.environ, **(env_extra or {}))
    t0 = time.perf_counter()
    done = subprocess.run(["guile", "--no-auto-compile", *args], env=env,
                          capture_output=True, text=True)
    if done.returncode != 0:
        raise SystemExit(f"guile failed: {done.stderr}")
    return (time.perf_counter() - t0) * 1000, done.stdout


def rss_probe(modules):
    code = (f"(use-modules {modules} (ice-9 rdelim))"
            "(call-with-input-file \"/proc/self/status\" (lambda (p) (let loop ((l (read-line p))) (unless (eof-object? l) (when (or (string-prefix? \"VmRSS\" l) (string-prefix? \"VmHWM\" l)) (display l) (newline)) (loop (read-line p))))))")
    return code


results = []
def emit(line):
    results.append(line)
    print(line, flush=True)


emit(f"# hearth panel open latency, {runs} runs each, ms")
emit(f"# hearth: {hearth}   scheme: {scheme}")
emit(f"# nested output: {output}")

# Warm the file cache so the first run is not a disk read.
guile_run(["-L", scheme, "-c", "(use-modules (desktop-ui))"])

for compiled_flag, label in ((False, "uncompiled (--no-auto-compile, spawn path)"),
                             (True, "compiled (guild compile, -C tmpdir)")):
    args = ["-L", scheme] + (["-C", compiled] if compiled_flag else [])
    times = [guile_run(args + ["-c", "(use-modules (desktop-ui))"])[0] for _ in range(runs)]
    emit(row(f"guile load desktop-ui, {label}", times))
    for panel in panels:
        mods = OWN[panel]
        times = [guile_run(args + ["-c", f"(use-modules {mods})"])[0] for _ in range(runs)]
        emit(row(f"guile load {mods} only, {label}", times))

for panel in panels:
    mods = OWN[panel]
    for flag_label, args in (("uncompiled", ["-L", scheme]), ("compiled", ["-L", scheme, "-C", compiled])):
        for scope, m in (("desktop-ui", "(desktop-ui)"), (f"{mods} only", mods)):
            _, out = guile_run(args + ["-c", rss_probe(m)])
            fields = dict(line.split(":") for line in out.strip().splitlines())
            emit(f"RSS guile + {scope}, {flag_label}: " +
                 ", ".join(f"{k} {int(v.split()[0]) / 1024:.1f} MiB" for k, v in sorted(fields.items())))

# Renderer alone: the stage window with no producer, until its first frame.
renderer_sock = os.path.join(runtime, "bench-renderer-control.sock")
renderer_ui = os.path.join(runtime, "bench-renderer-ui.sock")
renderer_argv = [hearth, "--stage", "--stage-visible", "--stage-exit-on-hide",
                 "--monitor", output, "--channel", "desktop",
                 "--ui-socket", renderer_ui, "--stage-control", renderer_sock]
times = []
for _ in range(runs + 1):
    for p in (renderer_sock, renderer_ui):
        if os.path.exists(p):
            os.unlink(p)
    times.append(until_presented(renderer_argv, dict(os.environ), renderer_sock,
                                 lambda r: r.get("visible") and r.get("frames", 0) >= 1))
emit(row("renderer cold start to first frame (no producer)", times[1:]))

# End to end: the real spawn path, the first frame that carries panel content.
for panel in panels:
    env = dict(os.environ)
    anchor = ["--anchor", output, "right", "1856", "108", "64", "24"]
    times = []
    for _ in range(runs + 1):
        times.append(until_presented([hearth, "panel", panel, *anchor], env, control,
                                     lambda r: r.get("visible") and r.get("presented")))
    emit(row(f"end-to-end hearth panel {panel} (popout)", times[1:]))

    peak = []
    proc = subprocess.Popen([hearth, "panel", panel, *anchor], env=env, start_new_session=True,
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.time() + 20
        while time.time() < deadline:
            report = status(control) if os.path.exists(control) else None
            if report and report.get("presented"):
                break
            time.sleep(0.01)
        time.sleep(0.5)
        groups = subprocess.run(["ps", "-o", "pid=,rss=,args=", "-g", str(proc.pid)],
                                capture_output=True, text=True).stdout.splitlines()
        for line in groups:
            pid, rss, args = line.split(None, 2)
            kind = "controller" if "guile" in args.split()[0] else "renderer" if "--stage" in args else "other (launcher, workers)"
            emit(f"RSS live {panel} {kind}: {int(rss) / 1024:.1f} MiB")
    finally:
        stop(proc)
PY
