# Idea: the vision source's next steps

Status: idea, not scheduled. Additions to the vision source (`plugins/cv_source`) once there's a use for them; the plugin is complete without them.

## The model graph as a transform

The vision source runs its graph on frames from one input. The same engine (model loading, pre-processing, decoders, the graph's nodes) could run on events instead: a transform that takes an image or a tensor from each event's payload (a BYTES field with an image content type, or a packed array) and emits what the models found. Uses: a camera's frames sent by another plugin, images arriving over HTTP or MQTT, a second model on crops another node emitted, ML on sensor data (anomaly detection on a window of readings).

What it needs: the engine split from the source's ingest (a library both plugins use), payload ↔ frame / tensor conversion with its schema, and a decision on per-event cost (a slow model holds its input's ack: the transform's `max_unacked` and the hub's redelivery apply).

## More decoder families

Decoders are added as models need them. Candidates: instance segmentation masks as polygons, anomaly maps, OCR on detected text regions (detection → crop → recognition already works as a graph; a combined decoder may be simpler), and clip-level models (action recognition over a window of frames, which needs a frame buffer node).

## Vendor NPUs as runtimes

Boards with an NPU (Hailo-8 / 8L on the Raspberry Pi AI kit, Rockchip's RKNN on RK3588 boards) run models compiled for them, not ONNX. Each would be a backend beside ONNX Runtime and tract (`src/backend/`): its own model files, `execution.device: npu`, and a release flavour that carries or loads the vendor's runtime library (licences permitting, like OpenH264: loaded at run time where they can't be shipped).

## Windows on a real machine

Windows builds are made and their layout checked, but haven't run: the server, plugin stop (Ctrl-Break, Job Object), the plugins, Media Foundation capture, DirectML. The process tests need `.cmd` equivalents of their shell scripts first.
