# Splash Monitor

<p align="center"><img src="https://raw.githubusercontent.com/cheton/splash-monitor/main/previews/demo.gif" alt="Splash Monitor showing inference throughput, cache read/write graphs, per-core CPU utilization and temperatures, GPU and thermal state" width="900"></p>

<p align="center"><b>Terminal monitor for Splash inference on macOS: throughput, cache I/O, and per-core CPU temperatures in one Rust binary.</b></p>

<p align="center">
  <a href="https://github.com/cheton/splash-monitor/actions/workflows/ci.yml"><img src="https://github.com/cheton/splash-monitor/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <img src="https://img.shields.io/badge/macOS-Apple%20Silicon-000000?logo=apple&logoColor=white" alt="macOS">
  <img src="https://img.shields.io/badge/Rust-1.85%2B-dea584?logo=rust&logoColor=white" alt="Rust 1.85+">
  <img src="https://img.shields.io/badge/License-Apache_2.0-blue" alt="License: Apache-2.0">
</p>

[Previous-version full dashboard screenshot with CPU temperature history and 70°C / 80°C markers](docs/screenshots/full-dashboard.png)

## What you see

- Inference throughput and request phases: decode tokens/s, prefill rate, TTFT and decode gap percentiles.
- Splash cache read/write MiB/s from server counters, with in-session history graphs.
- Per-core CPU utilization and die temperatures when the terminal has room; otherwise, a sensor summary.
- GPU utilization and power, plus the Splash thermal state.
- macOS memory pressure, free index, compressed and wired memory, and swap usage and rates.
- Whole-device disk I/O for the configured cache volume.

## Interactive pages

| Key | Page | What it shows |
|:--|:--|:--|
| `1` | **Overview** (default) | Model and request counts, decode trend, prefill average, latency percentiles, cache reuse, and engine memory. In gateway mode, this page reports gateway-wide requests, throughput, and memory rather than attributing totals to one model. |
| `2` | **Engine** | Cache throughput and reuse, KV spill, context bounds, and memory settings. In gateway mode, the first reported active model and the selected cache model are identified separately. |
| `3` | **Local** | CPU/GPU load and temperatures, macOS memory pressure and swap, and whole-device disk I/O for the Mac running the monitor. |

Press `Tab` or `Shift+Tab` to cycle through the pages, or `q` to quit. Page
switches and terminal resizes redraw the last sample without creating a new
sample or CSV row. At `80×24`, the Local page still includes disk I/O; smaller
terminals give priority to summary readings. `--once` keeps the original
single-frame output, with no page navigation.

## Install

```text
git clone https://github.com/cheton/splash-monitor.git
cd splash-monitor
cargo build --release
./target/release/splash-monitor
```

The binary is self-contained: no external tools, no sensor helper, no daemon and no sudo.

## Requirements

| | Requirement |
|:--|:--|
| **Run** | macOS on Apple Silicon, a reachable Splash `GET /status` endpoint |
| **Build** | Rust 1.85+, Apple Command Line Tools |

The machine that runs the binary needs no Rust toolchain.

## Options

| Option | Purpose |
|:--|:--|
| `-i, --interval SECONDS` | Refresh interval, default 5, minimum 1 |
| `-u, --url BASE_URL` | Splash base URL, default `http://127.0.0.1:18000` |
| `--api-key KEY` | Bearer token, when the server was started with `--api-key` or `SPLASH_API_KEY` |
| `--gateway URL` | oMLX gateway base URL; when `/status` fails, read `{gateway}/admin/api/stats` instead |
| `--gateway-key KEY` | Gateway Bearer token (`auth.api_key` in `~/.omlx/settings.json`) |
| `--notify-url URL` | POST interactive threshold crossings as JSON (off by default) |
| `-l, --log FILE` | Append one row per frame to a CSV file |
| `--cache-dir PATH` | Select the local device to monitor for disk I/O using `PATH`, default `$TMPDIR` |
| `--no-sensors` | Do not query hardware sensors |
| `--once` | Render one frame, then exit (works in a pipe) |
| `--no-color` | Disable colors |
| `--theme MODE` | Palette used for colors: `auto` (default), `dark`, `light` |
| `--debug-sensors` | Print macOS sensor diagnostics to stderr, then exit |
| `--json` | Print one telemetry JSON sample to stdout, then exit |
| `--fixtures PATH` | Read system telemetry from a JSON fixture file |
| `-h, --help` | Show help |

### Temperature and CPU alerts

The full dashboard shows the highest active CPU package temperature threshold
(80°C warning, 90°C critical) and a separate aggregate CPU warning above 70%.
Boundaries are strict: exactly 80.0°C raises no temperature alert and exactly
90.0°C raises only the warning. Each timer starts at the first sample strictly
above its threshold. A missing reading or a reading at or below the threshold
resets that timer.

The CPU temperature curve shows recent readings from left to right, newest
on the right. The `last` label measures the time from the first visible
reading to the last. A blank column separates readings more than 1.5 refresh
intervals apart. It marks a gap, not its duration.
The scale runs from ▁ (65°C or less) to █ (100°C or more) in 5°C steps.
Use the ▄ 80°C and ▆ 90°C markers to compare the curve with the thresholds.

Interactive mode rings the terminal bell and requests a macOS notification
once per crossing. A level rearms at 78°C, 88°C or 65% CPU, respectively.
A jump from below 80°C to above 90°C fires both levels. `--once` and `--json`
do not send alerts.

Sustained temperatures of 60–80°C are normal for Apple Silicon under load;
the 80°C / 90°C thresholds above are this app's alert policy, not Apple's
`ThermalState` classification.

**Phone alerts without running a server:** Install the ntfy app and subscribe
to a long, random topic on `ntfy.sh`. Replace `YOUR_RANDOM_TOPIC` below with
that same topic. Anyone who knows the topic can read or publish messages.

```sh
splash-monitor --notify-url "https://ntfy.sh/YOUR_RANDOM_TOPIC?tpl=yes&m=%7B%7B.level%7D%7D%3A%20%7B%7B.metric%7D%7D%20%7B%7B.value%7D%7D%20over%20%7B%7B.threshold%7D%7D"
```

The [inline template](https://docs.ntfy.sh/publish/#inline-templating) formats
the JSON as `critical: cpu_package_celsius 92.3 over 90`. Use the topic URL,
not the ntfy root endpoint, which requires a `topic` field in the body.

Other webhooks receive the same JSON by POST. Delivery is asynchronous, with
a three-second timeout and no retries. Example payload:

```json
{"level":"critical","metric":"cpu_package_celsius","value":92.3,"threshold":90.0,"over_for_seconds":0}
```

CPU usage uses `cpu_active_ratio` and a threshold of `0.7`. For providers
that need a different JSON schema, point `--notify-url` at a relay that maps
the event to the provider's fields. For example:

- Bark: POST `{"device_key":"YOUR_KEY","body":"CPU temperature over 90°C"}` to `https://api.day.app/push`.
- Pushcut: POST `{"text":"CPU temperature over 90°C"}` to `https://api.pushcut.io/YOUR_SECRET/notifications/CPU`.

### Environment variables

| Variable | Meaning |
|:--|:--|
| `SPLASH_URL` | Full base URL, same form as `--url` |
| `SPLASH_HOST` | Host only, default `127.0.0.1` |
| `SPLASH_PORT` | Port only, default `18000` |
| `SPLASH_API_KEY` | Bearer token, same form as `--api-key` |
| `SPLASH_GATEWAY_URL` | Full gateway base URL, same form as `--gateway` |
| `SPLASH_GATEWAY_API_KEY` | Gateway Bearer token, same form as `--gateway-key` |
| `SPLASH_CACHE_DIR` | Cache path to measure, overrides the `$TMPDIR` default |
| `SPLASH_THEME` | Default palette: `auto`, `dark`, `light` |

Precedence: `--url` > `SPLASH_URL` > `SPLASH_HOST` / `SPLASH_PORT` > default `http://127.0.0.1:18000`. `--theme` wins over `SPLASH_THEME`, and `--api-key` wins over `SPLASH_API_KEY`. A server that needs a key answers `401` to `/status`; the monitor then shows `OFFLINE`.

`auto` asks the terminal through `COLORFGBG`: a background index of 7 or 15 selects the light palette, anything else (including no hint at all) stays dark. `--no-color`, `NO_COLOR`, or `TERM=dumb` turn colors off entirely.

## Gateway fallback (oMLX)

oMLX starts the Splash engine with a random per-run key that it never shares,
so a machine managed by oMLX answers `401` on `/status`. When `--gateway` (or
`SPLASH_GATEWAY_URL`) is set and `/status` fails, the monitor instead reads
`GET {gateway}/admin/api/stats` with `--gateway-key` / `SPLASH_GATEWAY_API_KEY`
— the same payload oMLX's own web console renders. The header identifies the
`[GATEWAY]` source independently of its request status. A key without a URL
enables the fallback at `http://127.0.0.1:8000`.

Gateway totals cover throughput, request counts, and model memory. Cache hits,
restores, and occupancy are shown under the selected cache model, which may
differ from the active model. The gateway does not supply transferred cache
bytes, KV spill, TTFT p95, decode gap p95, cache write gating, or context bounds.

## Where the numbers come from

Panel titles identify the source: `[SPLASH]` readings come from the configured
`/status` endpoint; `[GATEWAY]` readings come from the oMLX gateway fallback;
`[LOCAL]` readings come from the Mac running the monitor, including when
accessed through SSH. These labels do not indicate whether the server is
physically remote.

| Splash `GET /status` | Displayed as |
|:--|:--|
| `memory_plan`, `memory_actual`, `memory_governor` | Metal allocation, limit, context window, resident bound |
| `metrics.*` | Decode tokens/s, prefill tokens/s, TTFT p95, decode gap p95, token totals |
| `active_requests`, `scheduler` | Request phases and queue depth |
| `disk.*`, `cache`, `kv_spill`, `thermal_state` | Cache capacity and I/O, hits, restores, KV spill, thermal class |

Cache persistence and write-gate flags show `true` or `false`; missing values
show `--`.

| macOS source | Reading |
|:--|:--|
| Mach `host_processor_info` ticks | Aggregate and per-core CPU utilization |
| IOHID `PMU tdie` services | CPU die temperatures |
| AppleSMC `Tg*` keys | GPU temperature |
| IOReport `GPU Stats`, `Energy Model` | GPU utilization and power |
| `host_statistics64`, `sysctl vm.swapusage`, `kern.memorystatus_vm_pressure_level` | Compressed and wired memory, swap counters, swap usage, pressure, free index |

## Rates, zeros and waiting frames

`Swap IN/OUT`, Splash cache `Read`/`Write`, local disk `Read`/`Write`, and
decode interval throughput (in tok/s) are differences between consecutive
samples. Decode throughput uses the endpoint's cumulative output token
counter, not the engine average or a single request. A missing counter is
unavailable. The first frame has no prior sample, so interval rates are not
available until the next valid sample. The default interval is 5 seconds, or
1 second with `--interval 1`. History graphs show only observed samples; the
decode graph starts over when switching between Splash and Gateway.

`0.00 MiB/s` is a measured zero, not a missing value. Sparklines show
observed rates; the full `--once` cache panels label an all-zero history
`Idle - no activity in observed samples`.

`Swap IN/OUT` counts pages the kernel moved to or from swap between two refreshes.
`Swap … GiB` is swap space in use right now (`sysctl vm.swapusage`). A Mac that
still holds swap from an earlier memory-pressure event but pages nothing during
your session shows a large GiB figure together with `0.00 MiB/s`. That is the
expected pair, not a failed probe.

For `--once`, the full layout (at least 100 columns by 30 rows) has Splash
Cache, Inference, and Memory/config panels on the left, and local CPU/GPU,
Memory, and Disk I/O panels on the right. Smaller single-frame layouts use a
compact view without the Disk I/O panel.

`Compressed history` shows the local physical memory occupied by the compressor,
not swap traffic or Splash memory. Older samples are on the left, newer samples
on the right; the refresh interval sets the time between samples. Its vertical
scale adjusts to the observed range, so the bottom is not necessarily zero and
small changes can appear large. The current value is shown above the graph.
Wired memory is non-pageable. These local readings are not Splash memory totals.
The compact `--once` layout retains swap-usage history and shows compressed
and wired gauges when space permits.

## CPU core temperatures

Values come from IOHID `PMU tdie` sensors, which are fewer than logical cores: 14 sensors against 18 cores on an M5 Pro.
Each core row reads the sensor at `core * sensor_count / core_count`, so this mapping is this project's own and is approximate. btop++ instead prints one row per sensor index.
Unavailable sensors render `--`, never `0°C`.

## Cache and disk

Splash reports its cache traffic but not its cache path. For local device I/O,
the monitor resolves a **path on the Mac running the monitor** to a device. By
default it uses that Mac's `$TMPDIR`, so `--cache-dir` is not needed when that
is the device you want to observe. Use `--cache-dir PATH` or `SPLASH_CACHE_DIR`
to choose a path on another device. Precedence: `--cache-dir` >
`SPLASH_CACHE_DIR` > `$TMPDIR`.

`[LOCAL] DISK I/O` reports the whole device, including every process, not Splash
alone. If Splash runs on another machine, the local path does not identify its
remote cache device. For Splash's own cache traffic, use the
`[SPLASH] CACHE / KV SPILL` panel, which reads the server's counters. If the
local path cannot be resolved, the Disk I/O panel reports the failure instead
of guessing a device.

Read and write sparklines show observed rates during this session, each scaled to its own history. Session totals add observed counter changes from the first valid sample; gaps and counter resets are not included. A device change starts a new history and totals.

## Logging

`--log FILE` writes this header once, then one row per sample:

```text
timestamp,metal_current_GiB,metal_peak_GiB,metal_limit_GiB,pressure,free_percent,swap_used_GiB,swap_in_MiB_s,swap_out_MiB_s,active_requests,kv_spilled_pages,kv_spilled_GiB,weights_released
```

Unavailable CSV values are written as `--`, including KV spill pages and bytes in gateway mode. A measured zero remains `0` (or `0.000` GiB).

## Development

```text
cargo test
cargo run -- --debug-sensors
cargo run -- --once --no-sensors
```

See [Interactive E2E screenshots](scripts/README.md#interactive-e2e-screenshots)
to verify the page changes and capture the actual terminal frames.

## License

Apache-2.0, see [LICENSE](LICENSE). Copyright 2026 cheton.

Sensor code is derived from [btop++](https://github.com/aristocratos/btop) (Apache-2.0, Copyright 2021 Aristocratos), rewritten in Rust for this project. The four derived files carry their own attribution and change notice in their file header.
