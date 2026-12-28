# Same-realm MessageChannel and ArrayBuffer transfer

MessageChannel already existed as a self-hosted shim, but it dispatched
regardless of the receiving port's start state and only disconnected the
sender on close. A receiver therefore got messages before `start()`, and
posting to a closed receiving port still invoked its handlers. A web UI
scheduler can accidentally keep executing work after teardown. The existing
public `structuredClone` also ignored transfer lists, while cloning views as
independent slices lost buffer identity, repeated references and byte offsets.

The channel now maintains private weak-keyed port state. The receiving queue
is initially disabled, starts on explicit `start()` or setting `onmessage`
(including null), and delivers exactly one message per scheduled callback.
The queue uses a cursor and clears consumed slots, limiting repeated shifting
and retained message payloads. Closing a receiver clears its queue, cancels
scheduled delivery and disentangles both peers; an already-posted outbound
message from a subsequently closed sender remains in the live receiver's
queue. The queue remains asynchronous and preserves structured clone snapshot
semantics. Read-only channel port accessors and incompatible receiver checks
prevent ordinary property replacement from faking the port state. The
existing timer embedding supplies the actual per-message microtask checkpoint.

`structuredClone` now accepts an ordinary `ArrayBuffer` transfer sequence in
options. Iteration and transfer validation precede serialization; source
buffers and iterator results remain rooted. Duplicate, detached, immutable,
shared and unsupported transferable objects fail rather than pretending to
transfer. Successful serialization detaches the sources; a failure leaves
untouched sources attached. Worker transfers reuse the same buffer validation
and preserve their existing delivery/overload behavior, with getter results
rooted through serialization. An ordinary cloned view refers to the whole
cloned buffer and preserves its offset, length, and alias relationships, even
when other members refer to that buffer or the same view. A `DataView` now
serializes through that same path. Ordinary resizable buffers retain their
maximum byte length. The current implementation snapshots bytes rather than
claiming a zero-copy transfer; shared-memory identity cloning is explicitly
unsupported.

## Real browser reference and predecessor reproduction

Official Chrome for Testing 159.0.8154.112, real local CDP: a port with an
EventTarget listener received no messages before `start()`; afterward the
message/microtask order was `1,micro:1,2,micro:2`, and the first message was a
snapshot taken before its source object was mutated. Setting `onmessage=null`
starts delivery to existing listeners. Closing a sender preserves previously
posted outbound messages; closing a receiver drops queued and future
incoming messages. Brand and argument errors match the reduced oracle.
An ArrayBuffer transfer detaches the source immediately; repeated buffer
references and views share the receiving copy. Invalid serialization and
repeated transfer-list entries leave the source buffer attached.

The real browser entrypoint regression runs an authored four-chunk UI
scheduler at 400×300, with a buffer posted to an unstarted receiving port,
then explicit start, interleaved promise microtasks and final port closure.
Chrome's exact result was `data-before=0`, `data-detached=0`, log
`true:true:2:42|received-micro|task1|micro1|task2|micro2|task3|micro3|task4|micro4`,
final text `4`, green status square. The test checks the same DOM and actual
pixel, as well as no timeout or script error.

An actual predecessor debug browser run used the preserved independent
observer-only candidate (headless SHA-256
`32c2f79d8d6aff2b1788066f75fe52fcf423b3c79fb0cf7d132bb862e74ad3ca`),
whose messaging and clone code was unchanged from main `baeaf75`.
On the very same authored fixture it reported source buffer length 8, bad
cloned identity and byte offset `false:false:0:42`, 852 entries already in
the log at the pre-start check in this run, and after attempting to close
the scheduler still delivered/reposted task 99 until the 5-second timeout.
Final text was `99`, with timed_out=true (5010 ms). That is a concrete
behavioral failure, not an elapsed-time benchmark. The exact number of
wrong callbacks is host-dependent and not asserted as a general metric.

## Scope

This is not a claim of full HTML messaging or structured serialization
conformance. MessagePorts themselves are not transferable across workers or
other realms; the same-realm shim uses timers rather than a distinct native
posted-message task source and does not upgrade trusted-event semantics.
Cross-origin Window messaging, BroadcastChannel isolation, full WebIDL
conversion and iterator closing behavior, SharedArrayBuffer clone identity,
all platform object serializers and zero-copy transfer remain outside this
slice. No live website, Chrome performance ranking or full WPT pass is
asserted. All fixtures are authored local content.
