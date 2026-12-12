# RCRemote performance regression checks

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

The comparator rejects missing or extra groups or trials, duplicate trials within a group, differing paired durations, unexpected fields, invalid values and mixed provenance. A trial identifier may be reused across groups. Input order has no effect.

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
