# Idea: idempotency keys for inbound requests

Status: partly adopted. A node can drop events by an idempotency key from their payload (`runtime.dedup`; README, *Duplicates*), in memory or in its queue store. What's left is the HTTP source's side: its own setting for the header, and answering a repeat with the first request's answer.

## Problem

With `ack_mode: confirmed`, an HTTP client that retries after a lost answer sends the same request twice, and the HTTP source emits two events. Delivery is at least once; downstream can't tell a retry from a new request.

## Sketch

- An `idempotency_key_header` setting (e.g. `Idempotency-Key`): its value is copied into the event (a field in the envelope), so downstream can dedupe.
- Optionally, the source dedupes itself: a bounded window of recent keys (count and age) in memory, or in the node's folder for restarts; a repeated key within the window gets the first request's answer without a new event.
