# Single-track MSE buffer removal

The Media Source Extensions [removeSourceBuffer algorithm](https://www.w3.org/TR/media-source-2/#dom-mediasource-removesourcebuffer) is now connected to the existing bounded single-video-track pipeline. A player can discard an obsolete buffer and attach a fresh one to the same still-open MediaSource instead of tearing down the complete URL attachment.

The operation verifies the receiver and buffer brand and exact ownership. A pending append is invalidated before the queued abort and updateend events. The live sourceBuffers and activeSourceBuffers lists lose the removed identity; stale append tasks cannot commit data to its replacement. Removal of an initialized track releases the associated decoder and clears its published frame in the next media pump, while preserving the media source, duration, current position and playback intent. Removing a buffer from an ended source does not implicitly reopen it.

Verification uses locally authored silent AVC footage already in the repository. The new Page integration cases drive JavaScript media events and actual decoded frame resources. On the original engine commit 9fa5d84, the pending-append case fails with removeSourceBuffer undefined/not callable. With the implementation, it and a real playback/replacement case pass:

```sh
cargo test --locked -p render-core --test mse_remove_source_buffer
```

This does **not** add separate audio/video buffers, arbitrary range removal, timestampOffset, abort/reset-parser, changeType, adaptive playback or new codec support. No video website compatibility or real-time 4K claim follows from this single-track lifecycle test.
