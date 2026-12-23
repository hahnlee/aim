# Performance baseline

`cargo aim bench` is the yardstick for performance work on the stack
(fork cost, binder, graphics fences, boot trimming): run it before and
after a change and compare the two reports.

```sh
cargo aim bench --runs 3                  # three boots; table of medians on stdout
cargo aim bench --compare A.json B.json   # the change of every median, A to B
```

Each run writes nothing outside `target/aim/bench/`: the report
`<timestamp>.json` (UTC), the guest-init log of each run, the fixtures in
`bin/` and each run's data image `data-<n>.asif` with its runtime
directory `data-<n>.run` (docs/storage.md; removed after the run unless
`--keep`). The report holds the git sha (and whether the tree was dirty),
the machine (model, CPU, cores, memory, macOS), the method, every run's
metrics and each metric's median, min, max and count.

## Method

Every run is one boot of a **fresh data image** with the flags of
`cargo aim boot`: aim-display (`--size 1080x1920`) and `guest-init --run
--gpu <ANGLE> --display <socket>`. The image has no boot animation
(`debug.sf.nobootanimation`, docs/boot-status.md), so nothing is excluded;
the bench changes no image, device configuration or setting.

Guest commands (`getprop`, `logcat`, `am`, `pm`, `input`, `dumpsys`, the
fixtures) run as root through another `linux-run` on the boot's path map and
binder host. Each launch or page load is repeated three times per run; a
run records their median. Metric names end in their unit; lower is better
except for `_count`.

| Metric | Signal |
| --- | --- |
| `boot.completed_s` | `getprop sys.boot_completed` polled every 0.5 s, from guest-init's spawn (±0.5 s) |
| `boot.zygote_s`, `boot.system_server_s`, `boot.pms_ready_s`, `boot.ams_ready_s`, `boot.enable_screen_s` | wall-clock times of `boot_progress_start`, `_system_run`, `_pms_ready`, `_ams_ready`, `_enable_screen` in the events log (`logcat -b events -v epoch`), from guest-init's spawn |
| `boot.processes_count`, `boot.rss_mb` | host `linux-run` processes whose command line names the boot's path map (services, fork children, exec'd programs) and the sum of their RSS, at boot completion. Shared pages count in every process. |
| `boot.settled_s` | when the guest's CPU use (the CPU time its processes gained over 5 s windows) first drops below 1.5 host cores, at most 180 s after boot completion; everything below is measured after it |
| `idle.cpu_cores`, `idle.processes_count`, `idle.rss_mb` | at that point: the guest's CPU use over 10 s, its processes and their RSS |
| `process.fork_p50_us` (p90, p99) | `fork_bench fork 200` (`crates/aim-build/src/bench/fork_bench.c`): `fork()`, the child `_exit(0)`s, `waitpid()`, timed in the guest |
| `process.fork_exec_p50_us` (p90, p99) | `fork_bench spawn 50`: the same with the child exec'ing `/system/bin/true` |
| `binder.ping_p50_us` (p90, p99) | the servicemanager ping fixture (`crates/aim-linux-abi/tests/fixtures/binder_ping.c`), `ping 5000` |
| `settings.first_start_ms`, `settings.cold_start_ms`, `settings.warm_start_ms` | `am start -W` `TotalTime` (to the first frame) of `.homepage.SettingsHomepageActivity` (`.Settings` is a trampoline, whose cold launch reports no time): the first launch (`-S`) on its own, then the median of three cold launches (`-S`, force-stop) and of three warm ones (after `KEYCODE_HOME`). A launch reported in another state than asked for (a warm launch must be WARM or HOT), without a time, or not answered in 90 s is dropped. |
| `calculator.install_s`, `calculator.*_start_ms` | the same for Calculator (`first` is its first launch after install) from `_build/installed-apps` (installed from a copy in `/data/local/tmp`) |
| `chrome.install_s` | `pm install -r -g` of a copy of `_build/installed-apps/org.chromium.chrome`, host-timed |
| `chrome.first_start_ms`, `chrome.cold_start_ms`, `chrome.warm_start_ms` | as above. The first-run screens are skipped with Chrome's own command-line file (`--disable-fre --no-first-run --no-default-browser-check`), read for the debug app (`am set-debug-app --persistent`) |
| `chrome.load_example_s`, `chrome.load_wikipedia_s` | from `am start -a VIEW -d URL` (a distinct `?aimbench=i` each time, so each is a new navigation) to the last change of the screen before it stays unchanged for 3 s ("visually complete"). The screen is aim-display's last presented buffer (its SIGUSR1 capture), hashed every ~0.2 s. The first load of a page has a cold HTTP cache, the others a warm one. A load does not count when a Chrome child process (renderer, GPU) died during it (`Child process died` in logcat) or when the middle 60 % of the settled screen is one color (nothing drawn). |
| `<app>.scroll_janky_pct`, `<app>.scroll_frame_p50_ms` (p90, p99), `<app>.scroll_frames_count` | `dumpsys gfxinfo PKG reset`, ten `input swipe`s (five down, five up, 300 ms each), then `dumpsys gfxinfo PKG` (its first process; nothing when it rendered no frame). For Chrome these are the browser's HWUI frames (toolbar, bottom bar); the page itself is composited by Chrome's GPU process and is not in them. `dumpsys SurfaceFlinger --latency` would cover it, but returns no frame history on this image. |
| `chrome.processes_count`, `chrome.rss_mb` | as `boot.*`, with Chrome running and the Wikipedia page loaded |

Why these signals: `am start -W` is the platform's own launch metric;
Chrome has no stable "page loaded" log line, and its web content never
passes through HWUI, so the only signal that covers the whole page (layout,
images, the progress bar ending) without instrumenting Chrome is the
composited screen. Its resolution is the ~0.2 s poll; a page with endless
animation would never settle and is cut at 60 s.

GMS and dexopt keep the guest busy for a while after a first boot
(`idle.cpu_cores`), so what follows boot is measured on a busy guest. Compare
A/B runs made the same way in the same session. Recorded results are in
[boot performance](boot-status/performance.md).

