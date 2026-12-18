# Benchmark (v0.1.0)

The tables below are the **v0.1.0 benchmark** published on the Modu AI Harness
page of the Modu website (<https://moduai.com.cn/harness.html>). Values are
transcribed unchanged from the published tables.

> **Scope and caveats (from the source page)**
>
> - The benchmark covers Modu harness **v0.1.0**; this repository is a newer
>   version (`0.5.x`).
> - The 100-concurrent-session values for **modu** and **jcode** are
>   **measured**. Rows marked *estimated* are extrapolated estimates.
> - The test environment, workload, and the footnote text of the original
>   table were not supplied. A few startup values carry footnote markers in
>   the original; they are reproduced here without the marker.
> - Startup time is not model inference speed.
> - Cache hit rate is not measured in this benchmark. Cache benefits depend on
>   the model provider, prefix consistency, and cache lifetime.

## Performance and resource comparison

| # | Agent | Stack | Startup (s) | Release size | Memory per session (MiB) | 100 concurrent sessions |
|---:|---|---|---:|---:|---:|---:|
| 1 | **modu 0.1.0** | Rust | 0.011 | 3.87 MB | 5.97 | 0.59 GiB (measured) |
| 2 | jcode 0.84.0 | Rust | 0.038 | 144.0 MB | 32.3 | 3.14 GiB (measured) |
| 3 | goose 1.45.0 | Rust | 0.065 | 250.3 MB | 175.3 | 15.4 GiB (estimated) |
| 4 | codex 0.155.1 | Rust | 0.120 | 218.2 MB | 312.6 | 31.2 GiB (estimated) |
| 5 | grok 1.0.34 | Rust | 0.192 | 136.4 MB | 177.8 | 13.2 GiB (estimated) |
| 6 | claude 2.1.278 | Bun/JS | 0.345 | 207.6 MB | 327.1 | 23.8 GiB (estimated) |
| 7 | dsh 0.1.5-rc.2 | TypeScript | 0.482 | 288 MB | 187.6 | 13.7 GiB (estimated) |
| 8 | qwen 0.24.1 | TypeScript | 1.047 | 119.3 MB | 478.6 | 22.3 GiB (estimated) |
| 9 | opencode 1.18.31 | TS on Bun | 1.381 | 137.8 MB | 278.2 | 39.2 GiB (estimated) |
| 10 | pi 0.85.1 | TypeScript | 1.800 | 20.9 MB | 225.4 | 12.1 GiB (estimated) |
| — | cursor-agent | Native | not measurable | 168.7 MB | — | — |

## Relative to modu

Multiples of modu's values; lower means less time or resource usage. Original
precision retained.

| Agent | Startup | Release size | Per session | 100 concurrent |
|---|---:|---:|---:|---:|
| **modu** | 1.0× | 1.0× | 1.0× | 1.0× |
| jcode | 3.5× | 37.2× | 5.4× | 5.4× |
| goose | 6.1× | 64.7× | 29.4× | 26.2× |
| codex | 11.2× | 56.4× | 52.4× | 53.3× |
| grok | 17.9× | 35.2× | 29.8× | 22.5× |
| claude | 32.3× | 53.6× | 54.8× | 40.6× |
| dsh | 45.0× | 74.4× | 31.4× | 23.4× |
| qwen | 97.8× | 30.8× | 80.2× | 38.1× |
| opencode | 129.0× | 35.6× | 46.6× | 66.9× |
| pi | 168.2× | 5.4× | 37.8× | 20.6× |

## Source tables

![v0.1.0 performance and resource comparison](benchmark/v0.1.0-benchmark.png)

![Relative to modu](benchmark/v0.1.0-relative.png)
