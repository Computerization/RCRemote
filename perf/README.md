# RCRemote performance regression checks

[RCRemote](../README.en.md) · [RCU](https://github.com/RulerCor/RCU) · [RCFRP](https://github.com/RulerCor/RCFRP) · [RCPROXY](https://github.com/RulerCor/RCPROXY)

For a deployment managed by [RCU CORE](https://github.com/RulerCor/RCU/blob/main/docs/deployment.en.md), record the RCRemote version and role used for each run. Keep native performance logs separate from the deployment plan. RCU operation events describe process changes and do not measure video quality.

Run the comparator locally with Node.js 22 or later. It uses the Node standard library and has no package installation step.

```sh
node perf/compare.mjs baseline.jsonl candidate.jsonl
node perf/compare.mjs baseline.jsonl candidate.jsonl --thresholds thresholds.json
node --test perf/compare.test.mjs
```

The comparator reads local files and writes a JSON report to stdout. It makes no network requests. The GitHub Actions workflow runs generated synthetic tests on Linux, Windows and macOS. It does not accept or upload measurement files. Keep raw logs, metric exports and measured reports outside the checkout.

## Prepare measured input

Export one JSON object per trial from existing benchmark logs or a measurement harness. Use the same instrumentation and sampling interval for baseline and candidate. For each group, run at least three paired trials. Keep the hardware, network conditions and workload comparable, and assign each pair the same trial identifier. Use stable aliases for the two endpoint devices and the path. Do not use names, IPs, invite codes, or tokens. Use the scenario label to distinguish workloads or operating conditions that cannot be pooled. Keep the collection duration consistent within a group.

The comparator requires the following fields. This example is tagged synthetic and is one record, not a complete input file.

```json
{"kind":"synthetic","trial":"1","source":"host-a","destination":"viewer-a","width":1920,"height":1080,"codec":"h264","target_fps":60,"path":"direct-lan","scenario":"desktop-motion","duration_ms":30000,"fps":58.4,"rtt_ms":21.2,"kbps":3140,"drops":2}
```

- Set `kind` to `measured` only for values collected from an actual run. Synthetic input requires `--synthetic`; the report also carries `kind`. The comparator checks the declared provenance and cannot independently verify a measurement.
- Use exact, case-sensitive labels across files. `source` and `destination` are directional. Width, height, target FPS, path, codec and scenario also must match. Use a path label that distinguishes transport and relay or network profile when those affect comparability.
- `duration_ms` is the measured interval after warm-up. `fps` is average delivered frames per second, `rtt_ms` is average round-trip time in milliseconds, `kbps` is average bitrate in decimal kilobits per second, and `drops` is the count of dropped frames in that interval. Use the same measurement points and drop definition in both runs.
- Aggregated logs that omit a required dimension, trial ID or metric cannot establish a valid pair on their own. Supply dimensions from the run configuration and derive metrics from the trial window when the source data supports it.

The comparator rejects missing or extra groups or trials, duplicate trials within a group, paired durations outside the configured tolerance, unexpected fields, invalid values and mixed provenance. A trial identifier may be reused across groups. Input order has no effect.

## Extract receiver logs locally

```sh
node perf/extract.mjs /local/run/baseline.json > /local/run/baseline.jsonl
node perf/extract.mjs /local/run/candidate.json > /local/run/candidate.jsonl
node perf/compare.mjs /local/run/baseline.jsonl /local/run/candidate.jsonl --duration-tolerance-ms 100
```

Create a local JSON manifest for each run using this structure. Set the kind to `measured` only for captured RCRemote logs. For authored or generated fixtures use `"kind": "synthetic"` and pass `--synthetic` to both commands. The extractor checks the declaration and cannot independently establish the file's origin.

```json
{
  "kind": "measured",
  "trials": [
    {
      "file": "viewer-trial-1.log",
      "trial": "trial-1",
      "source": "host-a",
      "destination": "viewer-a",
      "width": 1920,
      "height": 1080,
      "codec": "desktop",
      "target_fps": 60,
      "transport": "Direct",
      "path": "direct-lan",
      "scenario": "desktop-motion",
      "first_window": 3,
      "windows": 10
    }
  ]
}
```

- `file` is relative to the manifest directory unless absolute. For a log with more than one client session, add the 16-character lowercase hex `session` tag from the desired `[client:…]` record. Window numbering starts at 1 within that session and counts only `receive` records. Choose consecutive windows after warm-up. Use the same window count for paired trials and at least three distinct trials per comparison group.
- Supply pseudonyms for endpoints, path, scenario and trial. They use lowercase letters, digits and single hyphens, up to 24 characters. The CLI copies those aliases verbatim. The output omits log paths, raw session IDs, timestamps, free-form messages and unrelated fields. Keep manifests and raw logs local.
- The declared transport is one of `Direct`, `Relay` or `UdpPunch`. The receiver codec is `desktop` or `h264`. The extractor verifies codec in every selected record, and checks transport, ScreenInfo size and target FPS when the corresponding log context is present. ScreenInfo describes the advertised viewport. For resolution-controlled comparisons, ensure the setup holds the actual transmitted resolution fixed and matches that viewport. The logs cannot prove that there were no unreported changes within a window.
- FPS comes from total `frames` divided by the sum of `window_ms`. Bitrate and application ping RTT are time-weighted averages of the logged `kbps` and `rtt_ms`. A missing ping RTT invalidates a selected window. For this adapter, `drops` means receiver discards, computed from `invalid + replaced` as in RCRemote's client statistics. Use that same definition on both sides. `gap_recoveries` counts recovery events and is excluded.
- The output preserves the actual duration. Comparisons require exact paired durations by default. With `--duration-tolerance-ms`, a pair may differ by at most the requested milliseconds and 5% of the shorter duration. For accepted unequal pairs, the candidate discard count is scaled to the baseline interval. FPS, RTT and bitrate already have the same units in both trials.

## Thresholds and reporting

Each group reports sample medians and the median of per-pair changes in the direction of worse performance. Lower FPS is worse. Higher RTT, bitrate at the same workload, and drop count are worse under the default policy. A group fails when any median worsening exceeds the greater of its absolute threshold and its baseline median multiplied by its relative threshold. Exactly reaching a threshold passes.

These defaults are starting values for the metrics above. A custom file uses the same structure and must define all four metrics. Relative thresholds are fractions between zero and one.

```json
{
  "fps":    {"absolute": 2,   "relative": 0.05},
  "rtt_ms": {"absolute": 5,   "relative": 0.10},
  "kbps":   {"absolute": 100, "relative": 0.15},
  "drops":  {"absolute": 1,   "relative": 0.10}
}
```

Exit status `0` means all groups passed, `1` means at least one regression and produces the report, and `2` means the input or comparison was invalid and produces a diagnostic on stderr.
