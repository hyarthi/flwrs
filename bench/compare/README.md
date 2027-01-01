# flwrs next to other workflow tools

`compare.py` runs the same workflow in flwrs, Node-RED, eKuiper, n8n and Apache NiFi, one after the other, and measures memory, CPU use, latency and the highest rate. The figures in [How flwrs compares](https://github.com/hyarthi/flwrs/blob/main/docs/comparison.md#footprint) come from it. If a tool could be set up better, please [open an issue](https://github.com/hyarthi/flwrs/issues) or a pull request.

## The workflows

They take JSON messages from an MQTT broker and publish the result to it, at QoS 1. The first two get small messages (about 60 bytes).

- **`one`**: one calculation, Celsius to Fahrenheit. In flwrs it's a Lua script on the edge between the MQTT source and the MQTT sink.
- **`chain`**: 18 steps in a row, each adding 1 to a number. In flwrs each is a script transform, so a process of its own. It's the hardest case for flwrs: all handing over, hardly any work. flwrs' own way to do this is one script.
- **`analysis`**: vibration monitoring. A message (14 KB) has 1,024 samples for each of three axes. Each axis: mean, RMS, kurtosis, a 1,024-point FFT, and the closest of 500 fault signatures of 512 values. Then a score over the three. `one` runs next to it in the same tool, on topics of its own, to see what the heavy work does to it. The code is in [`analysis/`](analysis) and, for flwrs, in a small plugin, [`spectrum/`](spectrum).

## The rules

- Each tool runs alone in a container with 3 cores and 3 GB. The broker (1.5 cores) and the load generator have containers of their own on the same machine.
- `one` and `chain` are measured idle, at 100 and 1,000 messages/s, then with 256, 1,000 and 4,000 messages in flight for the highest rate. n8n gets lower rates: it runs out of memory at 1,000/s. `analysis` runs at 10/s and with 4, 16 and 64 in flight, then `one` alone at 100/s, with `analysis` at 10/s, and with 16 in flight.
- Latency is from the generator, through the broker and the tool, back to the generator, on one clock.
- Memory is PSS: what processes share is counted once, so flwrs' many processes aren't overcounted.
- The generator checks every result, and counts messages that hadn't come back 10 s after the end (`missing`).

## How the tools are set up

All run with their defaults, except:

- **n8n** doesn't store its executions.
- **NiFi** uses record processors, so messages arriving together travel as one batch. Processors wait 1 ms instead of 1 s when there's nothing to do, which brought latency from about 540 ms to 12 ms. `UpdateRecord` runs for 25 ms at a time. What couldn't be published is tried again. `analysis` is one Groovy script (compiled) on three messages at once; six weren't faster. Archiving finished content is off, and the provenance history is limited to 500 MB.
- **eKuiper** runs `chain` as 18 rules joined by its in-memory streams. It can't do `analysis` without a plugin.
- **Node-RED** and **n8n** do `analysis` in JavaScript, as three parallel nodes and a join, or with `--single` in one node, which was faster for both. Node-RED keeps the signatures in memory; n8n's Code node works them out for each run.
- **flwrs** does `analysis` with the plugin, as three nodes and the join plugin, or with `--single` in one node, which works on `--threads` messages at once (one, unless given). With `--lua`, script transforms do it, which work the signatures out for each message.

Node-RED's latency of 10 to 45 ms at low rates comes from how its MQTT client's small packets wait on the network, not from its flows.

## Running it

It needs Podman, Python 3 and the tools' images (about 3.5 GB, pulled on first use; the versions are at the top of `compare.py`). On Linux it reads the containers' memory with `sudo`, so it's made for a test machine. It was run on macOS; Linux isn't tested.

```sh
python3 bench/compare/compare.py --image <flwrs image> --plugins <folder>            # everything, about 40 minutes
python3 bench/compare/compare.py --image … --plugins … --quick                       # only whether each flow works
python3 bench/compare/compare.py --tools nodered,ekuiper --flows one                 # some of it
```

`--image` is a server image; `--plugins` a folder with the `mqtt-source`, `mqtt-sink`, `script-transform` and `join` packages for Linux, and `compare-spectrum`: `cargo trellis package bench/compare/spectrum` on Linux, or with `--target` elsewhere. Results go to `compare.jsonl` (`--out`), a JSON object per tool, flow and phase.

Leave the machine alone while it runs, and compare only figures from the same machine. Two runs here were mostly within 5% of each other; NiFi's highest rates varied by up to 35%.

## Results

[`results/20261231-m2.jsonl`](results/20261231-m2.jsonl): two rounds of each tool on an Apple M2 (8 cores, 24 GB, Podman's Linux VM with 6 cores and 8 GB), with flwrs 0.1.0 built from source before its release, with the release's settings. For flwrs' `chain`, `one`, `analysis` as three steps and as one step on one message at a time, a round only counts if the Mac's other programs stayed under 1.5 cores (at most one 2-second sample above it).
