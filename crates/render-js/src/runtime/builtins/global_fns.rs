#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::needless_ifs,
    clippy::too_many_lines,
    clippy::wrong_self_convention
)]

use crate::HistoryRequest;
use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::module::ImportPhase;
use crate::runtime::JsRuntime;
use crate::runtime::async_iteration::AsyncFromSyncMethod;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::convert::required_argument;
use crate::runtime::convert::{parse_float, parse_int};
use crate::runtime::coroutine_run::Resume;
use crate::runtime::types::ConsoleLevel;
use crate::runtime::types::ConsoleMessage;
use crate::runtime::types::JsMicrotask;
use crate::runtime::types::MAX_BUFFERED_CONSOLE_MESSAGES;
use crate::runtime::types::TimerKind;
use crate::utf16;
use crate::utf16::JsString;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use render_dom::{Dom, Node, NodeKind};
use sha1::Digest as _;

impl JsRuntime {
    fn base64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let first = chunk[0];
            let second = chunk.get(1).copied().unwrap_or(0);
            let third = chunk.get(2).copied().unwrap_or(0);
            output.push(TABLE[(first >> 2) as usize] as char);
            output.push(TABLE[((first & 0x03) << 4 | second >> 4) as usize] as char);
            if chunk.len() > 1 {
                output.push(TABLE[((second & 0x0f) << 2 | third >> 6) as usize] as char);
            } else {
                output.push('=');
            }
            if chunk.len() > 2 {
                output.push(TABLE[(third & 0x3f) as usize] as char);
            } else {
                output.push('=');
            }
        }
        output
    }

    /// Infra §"forgiving-base64 decode".
    ///
    /// Every rejection in the algorithm is the same exception: "throw an
    /// `InvalidCharacterError` `DOMException`". Making that a `DOMException`
    /// rather than the engine's generic `Error` is what lets
    /// `catch (e) { if (e.name === "InvalidCharacterError") ... }` - the form
    /// every base64 wrapper in the wild uses - take the right branch, and what
    /// makes `e instanceof DOMException` true instead of false.
    fn base64_decode(&mut self, text: &JsString) -> Result<JsString, JsError> {
        let invalid = |runtime: &mut Self| {
            runtime.dom_exception(
                DomExceptionName::InvalidCharacter,
                "The string to be decoded contains invalid characters",
            )
        };
        // Infra allows missing padding. Explicit padding must finish a quartet.
        // Stream directly from UTF-16 into Latin-1 code units, discarding tail bits.
        let mut decoded = Vec::with_capacity(text.len() / 4 * 3 + 2);
        let (mut accumulator, mut bits, mut padding) = (0_u16, 0_u8, 0_u8);
        for &unit in text.units() {
            let Ok(byte) = u8::try_from(unit) else {
                return Err(invalid(self));
            };
            let digit = match byte {
                b'\t' | b'\n' | 0x0c | b'\r' | b' ' => continue,
                b'=' if padding < 2 => {
                    padding += 1;
                    continue;
                }
                _ if padding != 0 => return Err(invalid(self)),
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err(invalid(self)),
            };
            accumulator = (accumulator << 6) | u16::from(digit);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                decoded.push((accumulator >> bits) & 255);
            }
        }
        if bits == 6 || (padding != 0 && bits != padding * 2) {
            return Err(invalid(self));
        }
        Ok(JsString::from_unit_vec(decoded))
    }

    pub(in crate::runtime) fn dispatch_residual_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::Host(index) => {
                let host = self.host_functions[index];
                host(self, dom, arguments)
            }
            NativeFunction::ThrowTypeError => Err(JsError::type_error(
                "'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them",
            )),
            NativeFunction::DomExceptionNameGetter
            | NativeFunction::DomExceptionMessageGetter
            | NativeFunction::DomExceptionCodeGetter => {
                self.dom_exception_accessor(receiver, function)
            }
            // `matchMedia` and the `MediaQueryList` listener methods are
            // observer machinery, so they are dispatched from `observers.rs`;
            // listing them here is what makes a missing arm a compile error
            // rather than a `TypeError` at runtime.
            NativeFunction::WindowMatchMedia
            | NativeFunction::MediaQueryListMediaGetter
            | NativeFunction::MediaQueryListMatchesGetter
            | NativeFunction::MediaQueryListAddEventListener
            | NativeFunction::MediaQueryListRemoveEventListener
            | NativeFunction::MediaQueryListAddListener
            | NativeFunction::MediaQueryListRemoveListener => {
                self.dispatch_observers_native(dom, function, receiver, arguments)
            }
            NativeFunction::CreateComment
            | NativeFunction::ReflectGet
            | NativeFunction::ReflectSet
            | NativeFunction::ReflectHas
            | NativeFunction::ReflectDeleteProperty
            | NativeFunction::ReflectOwnKeys
            | NativeFunction::ReflectGetOwnPropertyDescriptor
            | NativeFunction::ReflectDefineProperty
            | NativeFunction::ReflectConstruct
            | NativeFunction::ReflectApply
            | NativeFunction::ReflectGetPrototypeOf
            | NativeFunction::ReflectSetPrototypeOf
            | NativeFunction::ReflectIsExtensible
            | NativeFunction::ReflectPreventExtensions
            | NativeFunction::ProxyRevocable
            | NativeFunction::ProxyRevoke => {
                self.dispatch_proxy_native(dom, function, receiver, arguments)
            }
            NativeFunction::StorageGetItem
            | NativeFunction::StorageSetItem
            | NativeFunction::StorageRemoveItem
            | NativeFunction::StorageClear
            | NativeFunction::StorageKey => {
                self.dispatch_storage_native(dom, function, receiver, arguments)
            }
            // Fetch-domain functions are intercepted at the dispatch head in
            // `fetch.rs`; these arms exist so a new variant stays a compile
            // error here instead of a silent runtime gap.
            NativeFunction::GlobalFetch
            | NativeFunction::ResponseText
            | NativeFunction::ResponseJson
            | NativeFunction::ResponseArrayBuffer
            | NativeFunction::ResponseClone
            | NativeFunction::ResponseHeadersGet
            | NativeFunction::BlobText
            | NativeFunction::BlobArrayBuffer
            | NativeFunction::BlobSlice
            | NativeFunction::XhrOpen
            | NativeFunction::XhrSetRequestHeader
            | NativeFunction::XhrSend
            | NativeFunction::XhrGetResponseHeader
            | NativeFunction::XhrGetAllResponseHeaders
            | NativeFunction::AbortSignalAborted
            | NativeFunction::AbortSignalReason
            | NativeFunction::AbortControllerSignal
            | NativeFunction::AbortControllerAbort
            | NativeFunction::FormDataAppend
            | NativeFunction::FormDataGet
            | NativeFunction::FormDataSet
            | NativeFunction::FormDataHas
            | NativeFunction::FormDataDelete
            | NativeFunction::FormDataEntries => {
                self.dispatch_fetch_native(dom, function, receiver, arguments)
            }
            // The Encoding Standard and `DataView` share one dispatcher so the
            // chain has a single entry point for the buffer-oriented globals.
            NativeFunction::TextEncoderEncode
            | NativeFunction::TextEncoderEncodeInto
            | NativeFunction::TextDecoderDecode
            | NativeFunction::DataViewGetInt8
            | NativeFunction::DataViewGetUint8
            | NativeFunction::DataViewGetInt16
            | NativeFunction::DataViewGetUint16
            | NativeFunction::DataViewGetInt32
            | NativeFunction::DataViewGetUint32
            | NativeFunction::DataViewGetFloat32
            | NativeFunction::DataViewGetFloat64
            | NativeFunction::DataViewGetBigInt64
            | NativeFunction::DataViewGetBigUint64
            | NativeFunction::DataViewSetBigInt64
            | NativeFunction::DataViewSetBigUint64
            | NativeFunction::DataViewSetInt8
            | NativeFunction::DataViewSetUint8
            | NativeFunction::DataViewSetInt16
            | NativeFunction::DataViewSetUint16
            | NativeFunction::DataViewSetInt32
            | NativeFunction::DataViewSetUint32
            | NativeFunction::DataViewSetFloat32
            | NativeFunction::DataViewSetFloat64
            | NativeFunction::DataViewGetFloat16
            | NativeFunction::DataViewSetFloat16
            | NativeFunction::DataViewBufferGetter
            | NativeFunction::DataViewByteLengthGetter
            | NativeFunction::DataViewByteOffsetGetter
            | NativeFunction::ArrayBufferSlice
            | NativeFunction::ArrayBufferIsView
            | NativeFunction::ArrayBufferSpecies
            | NativeFunction::ArrayBufferByteLengthGetter
            | NativeFunction::ArrayBufferResizableGetter
            | NativeFunction::ArrayBufferMaxByteLengthGetter
            | NativeFunction::ArrayBufferDetachedGetter
            | NativeFunction::ArrayBufferImmutableGetter
            | NativeFunction::ArrayBufferResize
            | NativeFunction::ArrayBufferTransfer
            | NativeFunction::ArrayBufferTransferToFixedLength
            | NativeFunction::ArrayBufferTransferToImmutable
            | NativeFunction::ArrayBufferSliceToImmutable
            | NativeFunction::SharedArrayBufferByteLengthGetter
            | NativeFunction::SharedArrayBufferGrowableGetter
            | NativeFunction::SharedArrayBufferMaxByteLengthGetter
            | NativeFunction::SharedArrayBufferGrow
            | NativeFunction::SharedArrayBufferSlice => {
                self.dispatch_encoding_native(dom, function, receiver, arguments)
            }
            NativeFunction::GlobalStructuredClone => {
                self.dispatch_structured_clone_native(dom, function, receiver, arguments)
            }
            NativeFunction::Atomics(operation) => {
                self.dispatch_atomics_native(dom, operation, arguments)
            }
            NativeFunction::Temporal(kind, method) => {
                self.dispatch_temporal_native(dom, kind, method, receiver, arguments)
            }
            NativeFunction::Intl(operation) => {
                self.dispatch_intl_native(dom, operation, receiver, arguments)
            }
            NativeFunction::UrlCreateObjectUrl | NativeFunction::UrlRevokeObjectUrl => {
                self.dispatch_url_native(dom, function, receiver, arguments)
            }
            NativeFunction::MediaSource(operation) => {
                self.dispatch_mse_native(dom, operation, receiver, arguments)
            }
            // Video-domain functions are intercepted right after the DOM
            // dispatch in `video.rs`; route to it for the same reason.
            NativeFunction::VideoPlay
            | NativeFunction::VideoPause
            | NativeFunction::VideoLoad
            | NativeFunction::VideoCanPlayType => {
                self.dispatch_video_native(dom, function, receiver, arguments)
            }
            // The 2D canvas surface is dispatched in `canvas.rs`.
            NativeFunction::Canvas(_)
            | NativeFunction::CanvasGetter(_)
            | NativeFunction::CanvasSetter(_) => {
                self.dispatch_canvas_native(dom, function, receiver, arguments)
            }
            NativeFunction::AddEventListener => self.add_event_listener(dom, receiver, arguments),
            NativeFunction::RemoveEventListener => {
                self.remove_event_listener(dom, receiver, arguments)
            }
            NativeFunction::DispatchEvent => self.dispatch_event(dom, receiver, arguments),
            NativeFunction::WindowParentGetter
            | NativeFunction::WindowSelfGetter
            | NativeFunction::WindowParentSetter
            | NativeFunction::WindowSelfSetter
            | NativeFunction::WindowEventGetter
            | NativeFunction::WindowEventSetter => {
                self.window_replaceable_attribute(receiver, function, arguments)
            }
            NativeFunction::WindowLocationGetter | NativeFunction::DocumentLocationGetter => {
                self.location_attribute(receiver, function)
            }
            NativeFunction::WindowLocationSetter | NativeFunction::DocumentLocationSetter => {
                self.forward_location_assignment(dom, receiver, function, arguments)
            }
            NativeFunction::LocationHrefGetter => match self.realm.host(receiver) {
                Some(ObjectHost::Location(url)) => Ok(JsValue::String(url.to_string().into())),
                _ => Err(JsError::type_error("incompatible Location href receiver")),
            },
            NativeFunction::LocationHrefSetter => self.set_location_href(
                dom,
                receiver,
                arguments.first().unwrap_or(&JsValue::Undefined),
            ),
            NativeFunction::LocationToString => match self.realm.host(receiver) {
                Some(ObjectHost::Location(url)) => Ok(JsValue::String((url.to_string()).into())),
                _ => Err(JsError::type_error("incompatible Location method receiver")),
            },
            NativeFunction::LocationAssign | NativeFunction::LocationReplace => {
                self.request_location_navigation(receiver, arguments, function)
            }
            NativeFunction::LocationReload => self.request_location_reload(receiver),
            NativeFunction::ConsoleDebug
            | NativeFunction::ConsoleError
            | NativeFunction::ConsoleInfo
            | NativeFunction::ConsoleLog
            | NativeFunction::ConsoleWarn => self.console_write(function, arguments),
            NativeFunction::RequestAnimationFrame => {
                let callback = Self::require_callable_object(
                    required_argument(arguments, 0, "requestAnimationFrame")?,
                    &self.realm,
                )?;
                Ok(JsValue::Number(self.register_timer_entry(
                    callback,
                    0.0,
                    TimerKind::AnimationFrame,
                    Vec::new(),
                )))
            }
            NativeFunction::ClearTimeout | NativeFunction::ClearInterval => {
                Ok(self.cancel_timer(arguments))
            }
            NativeFunction::CancelAnimationFrame => Ok(self.cancel_timer(arguments)),
            NativeFunction::OffsetParentGet
            | NativeFunction::OffsetLeftGet
            | NativeFunction::OffsetTopGet => self.offset_property(dom, receiver, function),
            NativeFunction::GetBoundingClientRect => {
                let node = self.require_node(receiver)?;
                self.ensure_element_geometry(dom);
                Ok(self.element_rect_value(node))
            }
            NativeFunction::GetClientRects => {
                let node = self.require_node(receiver)?;
                self.ensure_element_geometry(dom);
                if let Some(metrics) = self.projected_element_metrics(node) {
                    let borders = metrics
                        .fragmented_borders
                        .clone()
                        .unwrap_or_else(|| vec![metrics.border]);
                    let rects = borders
                        .into_iter()
                        .map(|rect| self.rect_value(rect))
                        .collect::<Vec<_>>();
                    return Ok(JsValue::Object(self.create_array_from_values(&rects)?));
                }
                let borders = self
                    .element_metrics
                    .get(&node.as_u64())
                    .and_then(|metrics| metrics.fragmented_borders.clone())
                    .unwrap_or_else(|| {
                        self.element_geometry
                            .get(&node.as_u64())
                            .copied()
                            .into_iter()
                            .collect()
                    });
                let rects = borders
                    .into_iter()
                    .map(|mut rect| {
                        rect.x -= self.viewport.x;
                        rect.y -= self.viewport.y;
                        self.rect_value(rect)
                    })
                    .collect::<Vec<_>>();
                Ok(JsValue::Object(self.create_array_from_values(&rects)?))
            }
            NativeFunction::ScrollIntoView => self.scroll_into_view(dom, receiver, arguments),
            NativeFunction::ElementScrollTo | NativeFunction::ElementScrollBy => {
                self.element_scroll_method(dom, receiver, arguments, function)
            }
            NativeFunction::ElementScrollTopGet
            | NativeFunction::ElementScrollTopSet
            | NativeFunction::ElementScrollLeftGet
            | NativeFunction::ElementScrollLeftSet => {
                self.element_scroll_property(dom, receiver, arguments, function)
            }
            NativeFunction::SymbolDescription => match self.realm.host(receiver) {
                Some(ObjectHost::SymbolInstance(symbol)) => Ok(symbol
                    .description()
                    .map_or(JsValue::Undefined, |text| JsValue::String(text.clone()))),
                _ => Err(JsError::type_error(
                    "Symbol.prototype.description requires that 'this' be a Symbol",
                )),
            },
            NativeFunction::PromiseFinally
            | NativeFunction::PromiseFinallyPass
            | NativeFunction::PromiseFinallyReject => {
                self.dispatch_promise_native(dom, function, receiver, arguments)
            }
            NativeFunction::SymbolFor => {
                let key =
                    self.to_string_value(dom, arguments.first().unwrap_or(&JsValue::Undefined))?;
                Ok(JsValue::Symbol(self.symbol_for(key)))
            }
            NativeFunction::SymbolKeyFor => {
                let value = arguments.first().unwrap_or(&JsValue::Undefined);
                let result = match value {
                    JsValue::Symbol(symbol) => self
                        .global_symbol_registry
                        .iter()
                        .find(|(_, id)| **id == symbol.id())
                        .map(|(key, _)| JsValue::String(JsString::from_key(key)))
                        .unwrap_or(JsValue::Undefined),
                    _ => return Err(JsError::type_error("Symbol.keyFor requires a Symbol")),
                };
                Ok(result)
            }
            NativeFunction::ObjectDefineGetter
            | NativeFunction::ObjectDefineSetter
            | NativeFunction::ObjectLookupGetter
            | NativeFunction::ObjectLookupSetter
            | NativeFunction::ObjectProtoGetter
            | NativeFunction::ObjectProtoSetter
            | NativeFunction::ObjectPreventExtensions
            | NativeFunction::ObjectSeal
            | NativeFunction::ObjectFreeze
            | NativeFunction::ObjectIsExtensible
            | NativeFunction::ObjectIsSealed
            | NativeFunction::ObjectIsFrozen => {
                self.dispatch_object_native(dom, function, receiver, arguments)
            }
            NativeFunction::ShadowRealmEvaluate => {
                self.shadow_realm_evaluate(dom, &JsValue::Object(receiver), arguments)
            }
            NativeFunction::ShadowRealmImportValue => {
                self.shadow_realm_import_value(dom, &JsValue::Object(receiver), arguments)
            }
            NativeFunction::StrCharAt => self.string_char_at(dom, receiver, arguments),
            NativeFunction::StrCharCodeAt => self.string_char_code_at(dom, receiver, arguments),
            NativeFunction::StrIndexOf => self.string_index_of(dom, receiver, arguments, false),
            NativeFunction::StrLastIndexOf => self.string_index_of(dom, receiver, arguments, true),
            NativeFunction::StrIncludes => self.string_includes(dom, receiver, arguments),
            NativeFunction::StrStartsWith => {
                self.string_starts_or_ends_with(dom, receiver, arguments, true)
            }
            NativeFunction::StrEndsWith => {
                self.string_starts_or_ends_with(dom, receiver, arguments, false)
            }
            NativeFunction::StrSlice => self.string_slice(dom, receiver, arguments),
            NativeFunction::StrSubstring => self.string_substring(dom, receiver, arguments),
            NativeFunction::StrToLowerCase => self.string_to_case(dom, receiver, false),
            NativeFunction::StrToUpperCase => self.string_to_case(dom, receiver, true),
            NativeFunction::StrToLocaleLowerCase => {
                self.string_to_locale_case(dom, receiver, arguments, false)
            }
            NativeFunction::StrToLocaleUpperCase => {
                self.string_to_locale_case(dom, receiver, arguments, true)
            }
            NativeFunction::StrTrim => self.string_trim(dom, receiver),
            NativeFunction::ArrayAt
            | NativeFunction::ArrayFlat
            | NativeFunction::ArrayReduceRight
            | NativeFunction::ArrayFindLast
            | NativeFunction::ArrayFindLastIndex
            | NativeFunction::StrCodePointAt
            | NativeFunction::StrAt
            | NativeFunction::StrPadStart
            | NativeFunction::StrPadEnd
            | NativeFunction::StrTrimStart
            | NativeFunction::StrTrimEnd
            | NativeFunction::StrRepeat
            | NativeFunction::StrLocaleCompare
            | NativeFunction::StrNormalize
            | NativeFunction::StrReplaceAll
            | NativeFunction::StrIsWellFormed
            | NativeFunction::StrToWellFormed
            | NativeFunction::StrHtml(_) => {
                self.dispatch_string_native(dom, function, receiver, arguments)
            }
            NativeFunction::StrSplit => self.string_split(dom, receiver, arguments),
            NativeFunction::StrReplace => self.string_replace(dom, receiver, arguments),
            NativeFunction::StrMatch => self.string_match(dom, receiver, arguments),
            NativeFunction::StrMatchAll => self.string_match_all(dom, receiver, arguments),
            NativeFunction::StrSearch => self.string_search(dom, receiver, arguments),
            NativeFunction::StrConcat => self.string_concat(dom, receiver, arguments),
            NativeFunction::StrToString => {
                Ok(JsValue::String(self.require_string_object(receiver)?))
            }
            NativeFunction::StrForEach => {
                let text = self.require_string_receiver(dom, receiver)?;
                let callback = Self::require_callable_object(
                    required_argument(arguments, 0, "String.forEach")?,
                    &self.realm,
                )?;
                // This is an engine extension rather than a specified method,
                // so it *walks* the string the way the iterator does and
                // yields code points - but the index it reports has to be a
                // position in the string, so it is the code-unit offset of
                // each code point rather than a running counter.
                for (offset, character) in
                    text.to_lossy().chars().scan(0usize, |offset, character| {
                        let start = *offset;
                        *offset += character.len_utf16();
                        Some((start, character))
                    })
                {
                    #[allow(clippy::cast_precision_loss)]
                    let index = JsValue::Number(offset as f64);
                    self.call(
                        dom,
                        callback,
                        &[
                            JsValue::String((character.to_string()).into()),
                            index,
                            JsValue::Object(receiver),
                        ],
                    )?;
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::StrPush => Ok(JsValue::Number(
                self.require_string_receiver(dom, receiver)?.len() as f64,
            )),
            NativeFunction::StrIterator => self.string_iterator(dom, receiver),
            NativeFunction::WindowPostMessage => self.window_post_message(receiver, arguments),
            NativeFunction::WindowOpen => self.window_open(dom, arguments, receiver),
            NativeFunction::WindowScrollTo
            | NativeFunction::WindowScrollBy
            | NativeFunction::WindowScroll => self.window_scroll(dom, arguments, function),
            NativeFunction::QueueMicrotask => {
                let callback = Self::require_callable_object(
                    required_argument(arguments, 0, "queueMicrotask")?,
                    &self.realm,
                )?;
                self.pending_microtasks
                    .push(JsMicrotask::Callback(callback));
                Ok(JsValue::Undefined)
            }
            NativeFunction::GlobalEval => {
                // ECMA-262 19.2.1.1 with `direct` false: an indirect eval, which
                // runs in the global environment as sloppy code.
                let argument = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                self.perform_eval(dom, argument, false, false)
            }
            NativeFunction::GlobalImport => {
                self.dynamic_import(dom, arguments, ImportPhase::Evaluation)
            }
            NativeFunction::GlobalImportDefer => {
                self.dynamic_import(dom, arguments, ImportPhase::Defer)
            }
            NativeFunction::GlobalImportSource => {
                self.dynamic_import(dom, arguments, ImportPhase::Source)
            }
            NativeFunction::GlobalNoop => Ok(JsValue::Undefined),
            NativeFunction::StorageConstructor => Err(JsError::type_error("Illegal constructor")),
            NativeFunction::HistoryPushState => self.history_state_change(dom, arguments, false),
            NativeFunction::HistoryReplaceState => self.history_state_change(dom, arguments, true),
            NativeFunction::HistoryBack => {
                self.pending_history_requests
                    .push(HistoryRequest::Go { delta: -1 });
                Ok(JsValue::Undefined)
            }
            NativeFunction::HistoryForward => {
                self.pending_history_requests
                    .push(HistoryRequest::Go { delta: 1 });
                Ok(JsValue::Undefined)
            }
            NativeFunction::HistoryGo => {
                let delta = match arguments.first() {
                    None | Some(JsValue::Undefined) => 0.0,
                    Some(value) => self.to_number_value(dom, value)?,
                };
                let delta = if delta.is_finite() {
                    delta.trunc()
                } else {
                    0.0
                };
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "history deltas are small; the shell clamps them to the list"
                )]
                let delta = delta as isize;
                self.pending_history_requests
                    .push(HistoryRequest::Go { delta });
                Ok(JsValue::Undefined)
            }
            NativeFunction::CssSupports => css_supports(arguments),
            NativeFunction::GlobalEscape
            | NativeFunction::GlobalUnescape
            | NativeFunction::GlobalParseInt
            | NativeFunction::GlobalParseFloat
            | NativeFunction::GlobalEncodeURI
            | NativeFunction::GlobalEncodeURIComponent
            | NativeFunction::GlobalDecodeURI
            | NativeFunction::GlobalDecodeURIComponent => {
                self.string_argument_global(dom, function, arguments)
            }
            NativeFunction::GlobalAtob => {
                let text = self.to_string_value(dom, required_argument(arguments, 0, "atob")?)?;
                self.base64_decode(&text).map(JsValue::String)
            }
            NativeFunction::GlobalRandomBytes => {
                // The prelude's `crypto.getRandomValues` and `randomUUID` draw
                // from the operating system's generator through this, and
                // take it off the global object before any page script runs.
                let count = required_argument(arguments, 0, "random bytes")?.to_js_string();
                let count = count
                    .to_lossy()
                    .parse::<usize>()
                    .ok()
                    .filter(|count| *count <= 65_536);
                let Some(count) = count else {
                    return Err(self.range_error(
                        "byte length exceeds the 65536 bytes of entropy available per call",
                    ));
                };
                let mut bytes = vec![0_u8; count];
                getrandom::fill(&mut bytes)
                    .map_err(|error| JsError::dom(format!("no entropy source: {error}")))?;
                let values: Vec<JsValue> = bytes
                    .into_iter()
                    .map(|byte| JsValue::Number(f64::from(byte)))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            NativeFunction::GlobalDigest => {
                // The prelude's `SubtleCrypto.digest` converts the buffer
                // source and takes this host hook off the global object before
                // page scripts run, so an algorithm name and byte array cross
                // the boundary in one direction only.
                let algorithm = required_argument(arguments, 0, "digest")?
                    .to_js_string()
                    .to_lossy();
                let JsValue::Object(input) = required_argument(arguments, 1, "digest")? else {
                    return Err(JsError::type_error("digest requires a byte array"));
                };
                let values = self.array_elements_for(dom, *input)?;
                let mut bytes = Vec::with_capacity(values.len());
                for value in values {
                    let number = match value {
                        JsValue::Undefined => 0.0,
                        value => self.to_number_value(dom, &value)?,
                    };
                    let byte = if number.is_finite() {
                        #[allow(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "ToUint8 wraps the value into 0..=255 before the cast"
                        )]
                        {
                            number.trunc().rem_euclid(256.0) as u8
                        }
                    } else {
                        0
                    };
                    bytes.push(byte);
                }
                let digest = digest_bytes(&algorithm, &bytes)?;
                let values: Vec<JsValue> = digest
                    .into_iter()
                    .map(|byte| JsValue::Number(f64::from(byte)))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            NativeFunction::GlobalBtoa => {
                let text = self.to_string_value(dom, required_argument(arguments, 0, "btoa")?)?;
                // Infra §"base64 encode": "If the code point value of any
                // character in data is greater than 255, then throw an
                // `InvalidCharacterError` `DOMException`."
                // A unit above 0xFF is outside Latin-1, and so is a lone surrogate.
                let Some(bytes) = text
                    .units()
                    .iter()
                    .map(|&unit| u8::try_from(unit).ok())
                    .collect::<Option<Vec<u8>>>()
                else {
                    return Err(self.dom_exception(
                        DomExceptionName::InvalidCharacter,
                        "The string to be encoded contains characters outside of the Latin1 range",
                    ));
                };
                Ok(JsValue::String(JsString::from(Self::base64_encode(&bytes))))
            }
            NativeFunction::GlobalIsNaN => Ok(JsValue::Boolean(
                self.to_number_value(dom, arguments.first().unwrap_or(&JsValue::Undefined))?
                    .is_nan(),
            )),
            NativeFunction::GlobalIsFinite => Ok(JsValue::Boolean(
                self.to_number_value(dom, arguments.first().unwrap_or(&JsValue::Undefined))?
                    .is_finite(),
            )),
            NativeFunction::PerformanceNow => Ok(JsValue::Number(Self::monotonic_now_ms())),
            NativeFunction::PerformanceMark => self.performance_mark(arguments),
            NativeFunction::PerformanceMeasure => self.performance_measure(arguments),
            NativeFunction::PerformanceClearMarks => {
                self.performance_clear_entries("mark");
                Ok(JsValue::Undefined)
            }
            NativeFunction::PerformanceClearMeasures => {
                self.performance_clear_entries("measure");
                Ok(JsValue::Undefined)
            }
            NativeFunction::PerformanceGetEntries => self.performance_entries(None, None),
            NativeFunction::PerformanceGetEntriesByType => {
                let entry_type = required_argument(arguments, 0, "getEntriesByType")?
                    .to_js_string()
                    .to_lossy();
                self.performance_entries(Some(&entry_type), None)
            }
            NativeFunction::PerformanceGetEntriesByName => {
                let name = required_argument(arguments, 0, "getEntriesByName")?
                    .to_js_string()
                    .to_lossy();
                self.performance_entries(None, Some(&name))
            }
            NativeFunction::FunctionPrototype
            | NativeFunction::FunctionToString
            | NativeFunction::FunctionCall
            | NativeFunction::FunctionApply
            | NativeFunction::FunctionHasInstance
            | NativeFunction::FunctionBind => {
                unreachable!("Function prototype methods use arbitrary receivers")
            }
            NativeFunction::AppendChild => {
                self.dispatch_dom_native(dom, NativeFunction::AppendChild, receiver, arguments)
            }
            NativeFunction::ArrayConcat => {
                self.dispatch_array_native(dom, NativeFunction::ArrayConcat, receiver, arguments)
            }
            NativeFunction::ArrayEvery => {
                self.dispatch_array_native(dom, NativeFunction::ArrayEvery, receiver, arguments)
            }
            NativeFunction::ArrayFilter => {
                self.dispatch_array_native(dom, NativeFunction::ArrayFilter, receiver, arguments)
            }
            NativeFunction::ArrayFind => {
                self.dispatch_array_native(dom, NativeFunction::ArrayFind, receiver, arguments)
            }
            NativeFunction::ArrayFindIndex => {
                self.dispatch_array_native(dom, NativeFunction::ArrayFindIndex, receiver, arguments)
            }
            NativeFunction::ArrayForEach => {
                self.dispatch_array_native(dom, NativeFunction::ArrayForEach, receiver, arguments)
            }
            NativeFunction::ArrayFrom => {
                self.dispatch_array_native(dom, NativeFunction::ArrayFrom, receiver, arguments)
            }
            NativeFunction::ArrayIncludes => {
                self.dispatch_array_native(dom, NativeFunction::ArrayIncludes, receiver, arguments)
            }
            NativeFunction::ArrayIndexOf => {
                self.dispatch_array_native(dom, NativeFunction::ArrayIndexOf, receiver, arguments)
            }
            NativeFunction::ArrayIsArray => {
                self.dispatch_array_native(dom, NativeFunction::ArrayIsArray, receiver, arguments)
            }
            NativeFunction::ArrayJoin => {
                self.dispatch_array_native(dom, NativeFunction::ArrayJoin, receiver, arguments)
            }
            NativeFunction::ArrayMap => {
                self.dispatch_array_native(dom, NativeFunction::ArrayMap, receiver, arguments)
            }
            NativeFunction::ArrayLastIndexOf
            | NativeFunction::ArrayFlatMap
            | NativeFunction::ArrayToLocaleString
            | NativeFunction::ArrayOf
            | NativeFunction::ArraySpecies
            | NativeFunction::ArrayToSorted
            | NativeFunction::ArrayToReversed
            | NativeFunction::ArrayToSpliced
            | NativeFunction::ArrayWith
            | NativeFunction::ArrayFill
            | NativeFunction::ArrayCopyWithin
            | NativeFunction::ArrayFromAsync => {
                self.dispatch_array_native(dom, function, receiver, arguments)
            }
            NativeFunction::ArrayPop => {
                self.dispatch_array_native(dom, NativeFunction::ArrayPop, receiver, arguments)
            }
            NativeFunction::ArrayPrototypeToString => self.dispatch_array_native(
                dom,
                NativeFunction::ArrayPrototypeToString,
                receiver,
                arguments,
            ),
            NativeFunction::ArrayPush => {
                self.dispatch_array_native(dom, NativeFunction::ArrayPush, receiver, arguments)
            }
            NativeFunction::ArrayValues
            | NativeFunction::ArrayKeys
            | NativeFunction::ArrayEntries
            | NativeFunction::ArrayIteratorNext => {
                self.dispatch_array_native(dom, function, receiver, arguments)
            }
            NativeFunction::GeneratorNext => self.generator_resume(
                dom,
                receiver,
                Resume::Next(arguments.first().cloned().unwrap_or(JsValue::Undefined)),
            ),
            NativeFunction::GeneratorReturn => self.generator_resume(
                dom,
                receiver,
                Resume::Return(arguments.first().cloned().unwrap_or(JsValue::Undefined)),
            ),
            NativeFunction::GeneratorThrow => self.generator_resume(
                dom,
                receiver,
                Resume::Throw(arguments.first().cloned().unwrap_or(JsValue::Undefined)),
            ),
            NativeFunction::AsyncGeneratorNext => self.async_generator_request(
                dom,
                receiver,
                Resume::Next(arguments.first().cloned().unwrap_or(JsValue::Undefined)),
            ),
            NativeFunction::AsyncGeneratorReturn => self.async_generator_request(
                dom,
                receiver,
                Resume::Return(arguments.first().cloned().unwrap_or(JsValue::Undefined)),
            ),
            NativeFunction::AsyncGeneratorThrow => self.async_generator_request(
                dom,
                receiver,
                Resume::Throw(arguments.first().cloned().unwrap_or(JsValue::Undefined)),
            ),
            NativeFunction::AsyncFromSyncNext => {
                self.async_from_sync_method(dom, receiver, AsyncFromSyncMethod::Next, arguments)
            }
            NativeFunction::AsyncFromSyncReturn => {
                self.async_from_sync_method(dom, receiver, AsyncFromSyncMethod::Return, arguments)
            }
            NativeFunction::AsyncFromSyncThrow => {
                self.async_from_sync_method(dom, receiver, AsyncFromSyncMethod::Throw, arguments)
            }
            NativeFunction::AsyncIteratorPrototypeDispose => {
                self.async_iterator_dispose(dom, &JsValue::Object(receiver))
            }
            NativeFunction::IteratorConstructor
            | NativeFunction::IteratorFrom
            | NativeFunction::IteratorPrototypeIterator
            | NativeFunction::IteratorConstructorGet
            | NativeFunction::IteratorConstructorSet
            | NativeFunction::IteratorTagGet
            | NativeFunction::IteratorTagSet
            | NativeFunction::IteratorPrototypeDispose
            | NativeFunction::IteratorHelperNext
            | NativeFunction::IteratorHelperReturn
            | NativeFunction::IteratorMap
            | NativeFunction::IteratorFilter
            | NativeFunction::IteratorTake
            | NativeFunction::IteratorDrop
            | NativeFunction::IteratorFlatMap
            | NativeFunction::IteratorReduce
            | NativeFunction::IteratorToArray
            | NativeFunction::IteratorForEach
            | NativeFunction::IteratorSome
            | NativeFunction::IteratorEvery
            | NativeFunction::IteratorFind
            | NativeFunction::IteratorConcat
            | NativeFunction::IteratorChunks
            | NativeFunction::IteratorWindows
            | NativeFunction::IteratorIncludes
            | NativeFunction::IteratorJoin
            | NativeFunction::IteratorWrapNext
            | NativeFunction::IteratorWrapReturn
            | NativeFunction::IteratorZip
            | NativeFunction::IteratorZipKeyed => self
                .dispatch_iterator_native(dom, function, receiver, arguments)
                .unwrap_or_else(|| Err(JsError::type_error("iterator helper dispatch failed"))),
            NativeFunction::ArrayReduce => {
                self.dispatch_array_native(dom, NativeFunction::ArrayReduce, receiver, arguments)
            }
            NativeFunction::ArrayReverse => {
                self.dispatch_array_native(dom, NativeFunction::ArrayReverse, receiver, arguments)
            }
            NativeFunction::ArrayShift => {
                self.dispatch_array_native(dom, NativeFunction::ArrayShift, receiver, arguments)
            }
            NativeFunction::ArraySlice => {
                self.dispatch_array_native(dom, NativeFunction::ArraySlice, receiver, arguments)
            }
            NativeFunction::ArraySome => {
                self.dispatch_array_native(dom, NativeFunction::ArraySome, receiver, arguments)
            }
            NativeFunction::ArraySort => {
                self.dispatch_array_native(dom, NativeFunction::ArraySort, receiver, arguments)
            }
            NativeFunction::ArraySplice => {
                self.dispatch_array_native(dom, NativeFunction::ArraySplice, receiver, arguments)
            }
            NativeFunction::ArrayUnshift => {
                self.dispatch_array_native(dom, NativeFunction::ArrayUnshift, receiver, arguments)
            }
            NativeFunction::AttrGetName => {
                self.dispatch_dom_native(dom, NativeFunction::AttrGetName, receiver, arguments)
            }
            NativeFunction::AttrGetValue => {
                self.dispatch_dom_native(dom, NativeFunction::AttrGetValue, receiver, arguments)
            }
            NativeFunction::BoolToString => {
                self.dispatch_object_native(dom, NativeFunction::BoolToString, receiver, arguments)
            }
            NativeFunction::BoolValueOf => {
                self.dispatch_object_native(dom, NativeFunction::BoolValueOf, receiver, arguments)
            }
            NativeFunction::ClassListAdd => {
                self.dispatch_dom_native(dom, NativeFunction::ClassListAdd, receiver, arguments)
            }
            NativeFunction::ClassListContains => self.dispatch_dom_native(
                dom,
                NativeFunction::ClassListContains,
                receiver,
                arguments,
            ),
            NativeFunction::ClassListItem => {
                self.dispatch_dom_native(dom, NativeFunction::ClassListItem, receiver, arguments)
            }
            NativeFunction::ClassListRemove => {
                self.dispatch_dom_native(dom, NativeFunction::ClassListRemove, receiver, arguments)
            }
            NativeFunction::ClassListToString => self.dispatch_dom_native(
                dom,
                NativeFunction::ClassListToString,
                receiver,
                arguments,
            ),
            NativeFunction::ClassListReplace
            | NativeFunction::CollectionItem
            | NativeFunction::AllCollectionItem
            | NativeFunction::AllCollectionNamedItem
            | NativeFunction::AllCollectionLength
            | NativeFunction::DocumentAll
            | NativeFunction::CollectionNamedItem
            | NativeFunction::CollectionLength
            | NativeFunction::CharacterDataSubstringData
            | NativeFunction::CharacterDataAppendData
            | NativeFunction::CharacterDataInsertData
            | NativeFunction::CharacterDataDeleteData
            | NativeFunction::CharacterDataReplaceData
            | NativeFunction::ImplementationCreateDocumentType
            | NativeFunction::ImplementationCreateDocument
            | NativeFunction::ImplementationCreateHtmlDocument
            | NativeFunction::ParseFromString
            | NativeFunction::ImplementationHasFeature
            | NativeFunction::DocumentImplementation
            | NativeFunction::DocumentWrite
            | NativeFunction::DocumentWriteln
            | NativeFunction::DocumentOpen
            | NativeFunction::DocumentClose
            | NativeFunction::DocumentCurrentScript
            | NativeFunction::DialogShow
            | NativeFunction::DialogShowModal
            | NativeFunction::DialogClose
            | NativeFunction::DialogRequestClose
            | NativeFunction::DialogReturnValueGet
            | NativeFunction::DialogReturnValueSet
            | NativeFunction::AdoptNode
            | NativeFunction::NonElementGetElementById
            | NativeFunction::CreateElementNs
            | NativeFunction::SetAttributeNs
            | NativeFunction::GetAttributeNs
            | NativeFunction::HasAttributeNs
            | NativeFunction::RemoveAttributeNs
            | NativeFunction::GetElementsByTagNameNs
            | NativeFunction::CreateCdataSection
            | NativeFunction::CreateProcessingInstruction
            | NativeFunction::ImportNode
            | NativeFunction::IsSameNode
            | NativeFunction::NodeNormalize
            | NativeFunction::TextSplitText
            | NativeFunction::FormElements
            | NativeFunction::FormLength
            | NativeFunction::FormSubmit
            | NativeFunction::FormRequestSubmit
            | NativeFunction::FieldsetElements
            | NativeFunction::ControlForm
            | NativeFunction::DocumentForms
            | NativeFunction::RadioNodeListValue
            | NativeFunction::RadioNodeListSetValue
            | NativeFunction::InputCheckedGet
            | NativeFunction::InputCheckedSet
            | NativeFunction::InputDefaultCheckedGet
            | NativeFunction::InputDefaultCheckedSet
            | NativeFunction::InputIndeterminateGet
            | NativeFunction::InputIndeterminateSet => {
                self.dispatch_dom_native(dom, function, receiver, arguments)
            }
            NativeFunction::Range(op) => self.range_native(dom, op, receiver, arguments),
            NativeFunction::Selection(op) => self.selection_native(dom, op, receiver, arguments),
            NativeFunction::ClassListToggle => {
                self.dispatch_dom_native(dom, NativeFunction::ClassListToggle, receiver, arguments)
            }
            NativeFunction::Click => {
                self.dispatch_dom_native(dom, NativeFunction::Click, receiver, arguments)
            }
            NativeFunction::Focus => {
                self.dispatch_dom_native(dom, NativeFunction::Focus, receiver, arguments)
            }
            NativeFunction::Blur => {
                self.dispatch_dom_native(dom, NativeFunction::Blur, receiver, arguments)
            }
            NativeFunction::CloneNode => {
                self.dispatch_dom_native(dom, NativeFunction::CloneNode, receiver, arguments)
            }
            NativeFunction::WeakRefDeref => self.weak_ref_deref(receiver),
            NativeFunction::FinalizationRegister => self.finalization_register(receiver, arguments),
            NativeFunction::FinalizationUnregister => {
                self.finalization_unregister(receiver, arguments)
            }
            NativeFunction::CollectionAdd(_)
            | NativeFunction::CollectionClear(_)
            | NativeFunction::CollectionDelete(_)
            | NativeFunction::CollectionEntries(_)
            | NativeFunction::CollectionForEach(_)
            | NativeFunction::CollectionGet(_)
            | NativeFunction::CollectionGetOrInsert(_)
            | NativeFunction::CollectionGetOrInsertComputed(_)
            | NativeFunction::CollectionHas(_)
            | NativeFunction::CollectionKeys(_)
            | NativeFunction::CollectionSet(_)
            | NativeFunction::CollectionSize(_)
            | NativeFunction::CollectionValues(_)
            | NativeFunction::CollectionSpecies
            | NativeFunction::MapGroupBy => {
                self.dispatch_collections_native(dom, function, receiver, arguments)
            }
            NativeFunction::CollectionUnion
            | NativeFunction::CollectionIntersection
            | NativeFunction::CollectionDifference
            | NativeFunction::CollectionSymmetricDifference
            | NativeFunction::CollectionIsSubsetOf
            | NativeFunction::CollectionIsSupersetOf
            | NativeFunction::CollectionIsDisjointFrom => {
                self.dispatch_collections_native(dom, function, receiver, arguments)
            }
            NativeFunction::CompareDocumentPosition => self.dispatch_dom_native(
                dom,
                NativeFunction::CompareDocumentPosition,
                receiver,
                arguments,
            ),
            NativeFunction::Contains => {
                self.dispatch_dom_native(dom, NativeFunction::Contains, receiver, arguments)
            }
            NativeFunction::AttachShadow
            | NativeFunction::GetRootNode
            | NativeFunction::SlotAssign
            | NativeFunction::SlotAssignedNodes
            | NativeFunction::SlotAssignedElements => {
                self.dispatch_dom_native(dom, function, receiver, arguments)
            }
            NativeFunction::CreateDocumentFragment => self.dispatch_dom_native(
                dom,
                NativeFunction::CreateDocumentFragment,
                receiver,
                arguments,
            ),
            NativeFunction::CreateEvent => {
                self.dispatch_dom_native(dom, NativeFunction::CreateEvent, receiver, arguments)
            }
            NativeFunction::CreateElement => {
                self.dispatch_dom_native(dom, NativeFunction::CreateElement, receiver, arguments)
            }
            NativeFunction::CreateTextNode => {
                self.dispatch_dom_native(dom, NativeFunction::CreateTextNode, receiver, arguments)
            }
            NativeFunction::DateGetDate => {
                self.dispatch_date_native(dom, NativeFunction::DateGetDate, receiver, arguments)
            }
            NativeFunction::DateGetDay => {
                self.dispatch_date_native(dom, NativeFunction::DateGetDay, receiver, arguments)
            }
            NativeFunction::DateGetFullYear => {
                self.dispatch_date_native(dom, NativeFunction::DateGetFullYear, receiver, arguments)
            }
            NativeFunction::DateGetHours => {
                self.dispatch_date_native(dom, NativeFunction::DateGetHours, receiver, arguments)
            }
            NativeFunction::DateGetMilliseconds => self.dispatch_date_native(
                dom,
                NativeFunction::DateGetMilliseconds,
                receiver,
                arguments,
            ),
            NativeFunction::DateGetMinutes => {
                self.dispatch_date_native(dom, NativeFunction::DateGetMinutes, receiver, arguments)
            }
            NativeFunction::DateGetMonth => {
                self.dispatch_date_native(dom, NativeFunction::DateGetMonth, receiver, arguments)
            }
            NativeFunction::DateGetSeconds => {
                self.dispatch_date_native(dom, NativeFunction::DateGetSeconds, receiver, arguments)
            }
            NativeFunction::DateGetTimezoneOffset => self.dispatch_date_native(
                dom,
                NativeFunction::DateGetTimezoneOffset,
                receiver,
                arguments,
            ),
            NativeFunction::DateGetUTCDate => {
                self.dispatch_date_native(dom, NativeFunction::DateGetUTCDate, receiver, arguments)
            }
            NativeFunction::DateGetUTCDay => {
                self.dispatch_date_native(dom, NativeFunction::DateGetUTCDay, receiver, arguments)
            }
            NativeFunction::DateGetUTCFullYear => self.dispatch_date_native(
                dom,
                NativeFunction::DateGetUTCFullYear,
                receiver,
                arguments,
            ),
            NativeFunction::DateGetUTCHours => {
                self.dispatch_date_native(dom, NativeFunction::DateGetUTCHours, receiver, arguments)
            }
            NativeFunction::DateGetUTCMilliseconds => self.dispatch_date_native(
                dom,
                NativeFunction::DateGetUTCMilliseconds,
                receiver,
                arguments,
            ),
            NativeFunction::DateGetUTCMinutes => self.dispatch_date_native(
                dom,
                NativeFunction::DateGetUTCMinutes,
                receiver,
                arguments,
            ),
            NativeFunction::DateGetUTCMonth => {
                self.dispatch_date_native(dom, NativeFunction::DateGetUTCMonth, receiver, arguments)
            }
            NativeFunction::DateGetUTCSeconds => self.dispatch_date_native(
                dom,
                NativeFunction::DateGetUTCSeconds,
                receiver,
                arguments,
            ),
            NativeFunction::DateGetValue => {
                self.dispatch_date_native(dom, NativeFunction::DateGetValue, receiver, arguments)
            }
            NativeFunction::DateNow => {
                self.dispatch_date_native(dom, NativeFunction::DateNow, receiver, arguments)
            }
            NativeFunction::DateParse => {
                self.dispatch_date_native(dom, NativeFunction::DateParse, receiver, arguments)
            }
            NativeFunction::DateSetTime => {
                self.dispatch_date_native(dom, NativeFunction::DateSetTime, receiver, arguments)
            }
            NativeFunction::DateSetDate
            | NativeFunction::DateSetFullYear
            | NativeFunction::DateSetHours
            | NativeFunction::DateSetMilliseconds
            | NativeFunction::DateSetMinutes
            | NativeFunction::DateSetMonth
            | NativeFunction::DateSetSeconds
            | NativeFunction::DateSetUTCDate
            | NativeFunction::DateSetUTCFullYear
            | NativeFunction::DateSetUTCHours
            | NativeFunction::DateSetUTCMilliseconds
            | NativeFunction::DateSetUTCMinutes
            | NativeFunction::DateSetUTCMonth
            | NativeFunction::DateSetUTCSeconds
            | NativeFunction::DateSetYear
            | NativeFunction::DateGetYear
            | NativeFunction::DateToTimeString
            | NativeFunction::DateToLocaleString
            | NativeFunction::DateToLocaleDateString
            | NativeFunction::DateToLocaleTimeString
            | NativeFunction::DateSymbolToPrimitive => {
                self.dispatch_date_native(dom, function, receiver, arguments)
            }
            NativeFunction::DateToDateString => self.dispatch_date_native(
                dom,
                NativeFunction::DateToDateString,
                receiver,
                arguments,
            ),
            NativeFunction::DateToGMTString => {
                self.dispatch_date_native(dom, NativeFunction::DateToGMTString, receiver, arguments)
            }
            NativeFunction::DateToISOString => {
                self.dispatch_date_native(dom, NativeFunction::DateToISOString, receiver, arguments)
            }
            NativeFunction::DateToTemporalInstant => {
                self.dispatch_date_native(dom, function, receiver, arguments)
            }
            NativeFunction::DateToJSON => {
                self.dispatch_date_native(dom, NativeFunction::DateToJSON, receiver, arguments)
            }
            NativeFunction::DateToString => {
                self.dispatch_date_native(dom, NativeFunction::DateToString, receiver, arguments)
            }
            NativeFunction::DateUTC => {
                self.dispatch_date_native(dom, NativeFunction::DateUTC, receiver, arguments)
            }
            NativeFunction::DateValueOf => {
                self.dispatch_date_native(dom, NativeFunction::DateValueOf, receiver, arguments)
            }
            NativeFunction::ErrorIsError => {
                self.dispatch_object_native(dom, NativeFunction::ErrorIsError, receiver, arguments)
            }
            NativeFunction::ErrorCaptureStackTrace => self.dispatch_object_native(
                dom,
                NativeFunction::ErrorCaptureStackTrace,
                receiver,
                arguments,
            ),
            NativeFunction::ErrorPrototypeToString => self.dispatch_object_native(
                dom,
                NativeFunction::ErrorPrototypeToString,
                receiver,
                arguments,
            ),
            NativeFunction::ErrorStackGetter => self.dispatch_object_native(
                dom,
                NativeFunction::ErrorStackGetter,
                receiver,
                arguments,
            ),
            NativeFunction::ErrorStackSetter => self.dispatch_object_native(
                dom,
                NativeFunction::ErrorStackSetter,
                receiver,
                arguments,
            ),
            NativeFunction::EventPreventDefault
            | NativeFunction::EventGetCancelBubble
            | NativeFunction::EventSetCancelBubble
            | NativeFunction::EventGetReturnValue
            | NativeFunction::EventSetReturnValue
            | NativeFunction::EventGetDefaultPrevented
            | NativeFunction::EventGetIsTrusted
            | NativeFunction::EventInitEvent
            | NativeFunction::EventStopPropagation
            | NativeFunction::EventStopImmediatePropagation
            | NativeFunction::EventComposedPath
            | NativeFunction::MarkMouseEvent => {
                self.dispatch_events_native(dom, function, receiver, arguments)
            }
            NativeFunction::GetAttribute
            | NativeFunction::GetAttributeNode
            | NativeFunction::GetAttributeNodeNs
            | NativeFunction::GetAttributeNames => {
                self.dispatch_dom_native(dom, function, receiver, arguments)
            }
            NativeFunction::GetComputedStyle => {
                self.dispatch_dom_native(dom, NativeFunction::GetComputedStyle, receiver, arguments)
            }
            NativeFunction::GetElementById => {
                self.dispatch_dom_native(dom, NativeFunction::GetElementById, receiver, arguments)
            }
            NativeFunction::DocumentElementFromPoint => self.dispatch_dom_native(
                dom,
                NativeFunction::DocumentElementFromPoint,
                receiver,
                arguments,
            ),
            NativeFunction::DocumentElementsFromPoint => self.dispatch_dom_native(
                dom,
                NativeFunction::DocumentElementsFromPoint,
                receiver,
                arguments,
            ),
            NativeFunction::GetElementsByClassName => self.dispatch_dom_native(
                dom,
                NativeFunction::GetElementsByClassName,
                receiver,
                arguments,
            ),
            NativeFunction::GetElementsByTagName => self.dispatch_dom_native(
                dom,
                NativeFunction::GetElementsByTagName,
                receiver,
                arguments,
            ),
            NativeFunction::HasAttribute => {
                self.dispatch_dom_native(dom, NativeFunction::HasAttribute, receiver, arguments)
            }
            NativeFunction::InsertBefore => {
                self.dispatch_dom_native(dom, NativeFunction::InsertBefore, receiver, arguments)
            }
            NativeFunction::IntersectionDisconnect => self.dispatch_observers_native(
                dom,
                NativeFunction::IntersectionDisconnect,
                receiver,
                arguments,
            ),
            NativeFunction::IntersectionObserve => self.dispatch_observers_native(
                dom,
                NativeFunction::IntersectionObserve,
                receiver,
                arguments,
            ),
            NativeFunction::IntersectionTakeRecords => self.dispatch_observers_native(
                dom,
                NativeFunction::IntersectionTakeRecords,
                receiver,
                arguments,
            ),
            NativeFunction::IntersectionUnobserve => self.dispatch_observers_native(
                dom,
                NativeFunction::IntersectionUnobserve,
                receiver,
                arguments,
            ),
            NativeFunction::JsonParse => {
                self.dispatch_json_native(dom, NativeFunction::JsonParse, receiver, arguments)
            }
            NativeFunction::JsonStringify
            | NativeFunction::JsonRawJson
            | NativeFunction::JsonIsRawJson => {
                self.dispatch_json_native(dom, function, receiver, arguments)
            }
            NativeFunction::Matches | NativeFunction::Closest => {
                self.dispatch_dom_native(dom, function, receiver, arguments)
            }
            NativeFunction::MathOp(_)
            | NativeFunction::NumberOp(_)
            | NativeFunction::MathSumPrecise => {
                self.dispatch_math_native(dom, function, receiver, arguments)
            }
            NativeFunction::MathAbs => {
                self.dispatch_math_native(dom, NativeFunction::MathAbs, receiver, arguments)
            }
            NativeFunction::MathCeil => {
                self.dispatch_math_native(dom, NativeFunction::MathCeil, receiver, arguments)
            }
            NativeFunction::MathFloor => {
                self.dispatch_math_native(dom, NativeFunction::MathFloor, receiver, arguments)
            }
            NativeFunction::MathMax => {
                self.dispatch_math_native(dom, NativeFunction::MathMax, receiver, arguments)
            }
            NativeFunction::MathMin => {
                self.dispatch_math_native(dom, NativeFunction::MathMin, receiver, arguments)
            }
            NativeFunction::MathPow => {
                self.dispatch_math_native(dom, NativeFunction::MathPow, receiver, arguments)
            }
            NativeFunction::MathRandom => {
                self.dispatch_math_native(dom, NativeFunction::MathRandom, receiver, arguments)
            }
            NativeFunction::MathRound => {
                self.dispatch_math_native(dom, NativeFunction::MathRound, receiver, arguments)
            }
            NativeFunction::MathSqrt => {
                self.dispatch_math_native(dom, NativeFunction::MathSqrt, receiver, arguments)
            }
            NativeFunction::MutationDisconnect => self.dispatch_observers_native(
                dom,
                NativeFunction::MutationDisconnect,
                receiver,
                arguments,
            ),
            NativeFunction::MutationObserve => self.dispatch_observers_native(
                dom,
                NativeFunction::MutationObserve,
                receiver,
                arguments,
            ),
            NativeFunction::MutationTakeRecords => self.dispatch_observers_native(
                dom,
                NativeFunction::MutationTakeRecords,
                receiver,
                arguments,
            ),
            NativeFunction::ResizeDisconnect => self.dispatch_observers_native(
                dom,
                NativeFunction::ResizeDisconnect,
                receiver,
                arguments,
            ),
            NativeFunction::ResizeObserve => self.dispatch_observers_native(
                dom,
                NativeFunction::ResizeObserve,
                receiver,
                arguments,
            ),
            NativeFunction::ResizeTakeRecords => self.dispatch_observers_native(
                dom,
                NativeFunction::ResizeTakeRecords,
                receiver,
                arguments,
            ),
            NativeFunction::ResizeUnobserve => self.dispatch_observers_native(
                dom,
                NativeFunction::ResizeUnobserve,
                receiver,
                arguments,
            ),
            NativeFunction::NamedMapGetNamedItem | NativeFunction::NamedMapGetNamedItemNs => {
                self.dispatch_dom_native(dom, function, receiver, arguments)
            }
            NativeFunction::NamedMapItem => {
                self.dispatch_dom_native(dom, NativeFunction::NamedMapItem, receiver, arguments)
            }
            NativeFunction::NumToExponential
            | NativeFunction::NumToFixed
            | NativeFunction::NumToLocaleString => {
                self.dispatch_object_native(dom, function, receiver, arguments)
            }
            NativeFunction::NumToPrecision => self.dispatch_object_native(
                dom,
                NativeFunction::NumToPrecision,
                receiver,
                arguments,
            ),
            NativeFunction::NumToString => {
                self.dispatch_object_native(dom, NativeFunction::NumToString, receiver, arguments)
            }
            NativeFunction::NumValueOf => {
                self.dispatch_object_native(dom, NativeFunction::NumValueOf, receiver, arguments)
            }
            NativeFunction::ObjectAssign => {
                self.dispatch_object_native(dom, NativeFunction::ObjectAssign, receiver, arguments)
            }
            NativeFunction::ObjectCreate => {
                self.dispatch_object_native(dom, NativeFunction::ObjectCreate, receiver, arguments)
            }
            NativeFunction::ObjectDefineProperties => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectDefineProperties,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectDefineProperty => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectDefineProperty,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectSameValue
            | NativeFunction::ObjectFromEntries
            | NativeFunction::ObjectGroupBy => {
                self.dispatch_object_native(dom, function, receiver, arguments)
            }
            NativeFunction::ObjectEntries => {
                self.dispatch_object_native(dom, NativeFunction::ObjectEntries, receiver, arguments)
            }
            NativeFunction::ObjectGetOwnPropertyDescriptor => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectGetOwnPropertyDescriptor,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectGetOwnPropertyDescriptors => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectGetOwnPropertyDescriptors,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectGetOwnPropertyNames => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectGetOwnPropertyNames,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectGetOwnPropertySymbols => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectGetOwnPropertySymbols,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectGetPrototypeOf => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectGetPrototypeOf,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectSetPrototypeOf => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectSetPrototypeOf,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectHasOwn => {
                self.dispatch_object_native(dom, NativeFunction::ObjectHasOwn, receiver, arguments)
            }
            NativeFunction::ObjectKeys => {
                self.dispatch_object_native(dom, NativeFunction::ObjectKeys, receiver, arguments)
            }
            NativeFunction::ObjectPrototypeHasOwnProperty => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectPrototypeHasOwnProperty,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectPrototypeIsPrototypeOf => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectPrototypeIsPrototypeOf,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectPrototypePropertyIsEnumerable => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectPrototypePropertyIsEnumerable,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectPrototypeToLocaleString => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectPrototypeToLocaleString,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectPrototypeToString => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectPrototypeToString,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectPrototypeValueOf => self.dispatch_object_native(
                dom,
                NativeFunction::ObjectPrototypeValueOf,
                receiver,
                arguments,
            ),
            NativeFunction::ObjectValues => {
                self.dispatch_object_native(dom, NativeFunction::ObjectValues, receiver, arguments)
            }
            NativeFunction::PromiseCatch => {
                self.dispatch_promise_native(dom, NativeFunction::PromiseCatch, receiver, arguments)
            }
            NativeFunction::PromiseReject => self.dispatch_promise_native(
                dom,
                NativeFunction::PromiseReject,
                receiver,
                arguments,
            ),
            NativeFunction::PromiseResolve => self.dispatch_promise_native(
                dom,
                NativeFunction::PromiseResolve,
                receiver,
                arguments,
            ),
            NativeFunction::PromiseThen => {
                self.dispatch_promise_native(dom, NativeFunction::PromiseThen, receiver, arguments)
            }
            NativeFunction::QuerySelector => {
                self.dispatch_dom_native(dom, NativeFunction::QuerySelector, receiver, arguments)
            }
            NativeFunction::QuerySelectorAll => {
                self.dispatch_dom_native(dom, NativeFunction::QuerySelectorAll, receiver, arguments)
            }
            NativeFunction::RegExpExec => {
                self.dispatch_regexp_native(dom, NativeFunction::RegExpExec, receiver, arguments)
            }
            NativeFunction::RegExpTest => {
                self.dispatch_regexp_native(dom, NativeFunction::RegExpTest, receiver, arguments)
            }
            NativeFunction::RegExpToString => self.dispatch_regexp_native(
                dom,
                NativeFunction::RegExpToString,
                receiver,
                arguments,
            ),
            NativeFunction::RegExpCompile => {
                self.dispatch_regexp_native(dom, NativeFunction::RegExpCompile, receiver, arguments)
            }
            // The RegExp statics are dispatched with the other RegExp natives;
            // listing them keeps this match exhaustive.
            NativeFunction::RegExpStatic(_) | NativeFunction::RegExpStaticSetter(_) => {
                unreachable!("dispatched by the RegExp builtins")
            }
            NativeFunction::IteratorHostNext(_) => {
                unreachable!("dispatched by the iterator builtins")
            }
            // HTML §8.9: no Java plugin, so the capability query answers false.
            NativeFunction::NavigatorJavaEnabled => Ok(JsValue::Boolean(false)),
            NativeFunction::RegExpAccessor(_)
            | NativeFunction::RegExpSymbolMatch
            | NativeFunction::RegExpSymbolMatchAll
            | NativeFunction::RegExpSymbolReplace
            | NativeFunction::RegExpSymbolSearch
            | NativeFunction::RegExpSymbolSplit
            | NativeFunction::RegExpStringIteratorNext
            | NativeFunction::RegExpEscape
            | NativeFunction::RegExpSpecies => {
                self.dispatch_regexp_native(dom, function, receiver, arguments)
            }
            NativeFunction::RemoveAttribute => {
                self.dispatch_dom_native(dom, NativeFunction::RemoveAttribute, receiver, arguments)
            }
            NativeFunction::RemoveChild => {
                self.dispatch_dom_native(dom, NativeFunction::RemoveChild, receiver, arguments)
            }
            NativeFunction::RemoveNode => {
                self.dispatch_dom_native(dom, NativeFunction::RemoveNode, receiver, arguments)
            }
            NativeFunction::SetAttribute => self.dispatch_collections_native(
                dom,
                NativeFunction::SetAttribute,
                receiver,
                arguments,
            ),
            NativeFunction::SetInterval => self.dispatch_collections_native(
                dom,
                NativeFunction::SetInterval,
                receiver,
                arguments,
            ),
            NativeFunction::SetTimeout => self.dispatch_collections_native(
                dom,
                NativeFunction::SetTimeout,
                receiver,
                arguments,
            ),
            NativeFunction::StringFromCharCode => self.dispatch_string_native(
                dom,
                NativeFunction::StringFromCharCode,
                receiver,
                arguments,
            ),
            NativeFunction::StringFromCodePoint => self.dispatch_string_native(
                dom,
                NativeFunction::StringFromCodePoint,
                receiver,
                arguments,
            ),
            NativeFunction::StringRaw => {
                self.dispatch_string_native(dom, NativeFunction::StringRaw, receiver, arguments)
            }
            NativeFunction::StringSubstr => {
                self.dispatch_string_native(dom, NativeFunction::StringSubstr, receiver, arguments)
            }
            NativeFunction::StyleGetProperty => self.dispatch_style_native(
                dom,
                NativeFunction::StyleGetProperty,
                receiver,
                arguments,
            ),
            NativeFunction::StyleGetPropertyPriority => self.dispatch_style_native(
                dom,
                NativeFunction::StyleGetPropertyPriority,
                receiver,
                arguments,
            ),
            NativeFunction::StyleItem => {
                self.dispatch_style_native(dom, NativeFunction::StyleItem, receiver, arguments)
            }
            NativeFunction::StyleRemoveProperty => self.dispatch_style_native(
                dom,
                NativeFunction::StyleRemoveProperty,
                receiver,
                arguments,
            ),
            NativeFunction::StyleSetProperty => self.dispatch_style_native(
                dom,
                NativeFunction::StyleSetProperty,
                receiver,
                arguments,
            ),
            NativeFunction::StyleSheetInsertRule
            | NativeFunction::StyleSheetDeleteRule
            | NativeFunction::StyleSheetReplaceSync
            | NativeFunction::StyleSheetReplace
            | NativeFunction::CssRuleListItem
            | NativeFunction::StyleSheetListItem => {
                self.dispatch_style_native(dom, function, receiver, arguments)
            }
            NativeFunction::SymbolToString => self.dispatch_object_native(
                dom,
                NativeFunction::SymbolToString,
                receiver,
                arguments,
            ),
            NativeFunction::SymbolValueOf => {
                self.dispatch_object_native(dom, NativeFunction::SymbolValueOf, receiver, arguments)
            }
            NativeFunction::TypedArrayFill => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayFill,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayFilter => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayFilter,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayValues => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayValues,
                receiver,
                arguments,
            ),
            NativeFunction::DisposeStack(operation, kind) => {
                self.dispose_stack_native(dom, operation, kind, receiver, arguments)
            }
            NativeFunction::PromiseAll
            | NativeFunction::PromiseAllSettled
            | NativeFunction::PromiseAllKeyed
            | NativeFunction::PromiseAllSettledKeyed
            | NativeFunction::PromiseAny
            | NativeFunction::PromiseRace
            | NativeFunction::PromiseCombinatorElement
            | NativeFunction::PromiseWithResolvers
            | NativeFunction::PromiseTry
            | NativeFunction::PromiseSpecies
            | NativeFunction::PromiseValueThunk
            | NativeFunction::PromiseThrower
            | NativeFunction::PromiseResolveThenableJob
            | NativeFunction::PromiseCapabilityExecutor => {
                self.dispatch_promise_native(dom, function, receiver, arguments)
            }
            NativeFunction::TypedArrayForEach => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayForEach,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayFrom => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayFrom,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayIncludes => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayIncludes,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayIndexOf => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayIndexOf,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayJoin => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayJoin,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayToLocaleString => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayToLocaleString,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayMap => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArrayMap,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArraySet => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArraySet,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArraySlice => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArraySlice,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArraySubarray => self.dispatch_typed_array_native(
                dom,
                NativeFunction::TypedArraySubarray,
                receiver,
                arguments,
            ),
            NativeFunction::TypedArrayIntrinsic
            | NativeFunction::TypedArrayFromBase64
            | NativeFunction::TypedArrayFromHex
            | NativeFunction::TypedArraySetFromBase64
            | NativeFunction::TypedArraySetFromHex
            | NativeFunction::TypedArrayToBase64
            | NativeFunction::TypedArrayToHex
            | NativeFunction::TypedArrayOf
            | NativeFunction::TypedArrayKeys
            | NativeFunction::TypedArrayEntries
            | NativeFunction::TypedArrayAt
            | NativeFunction::TypedArrayCopyWithin
            | NativeFunction::TypedArrayEvery
            | NativeFunction::TypedArraySome
            | NativeFunction::TypedArrayFind
            | NativeFunction::TypedArrayFindIndex
            | NativeFunction::TypedArrayFindLast
            | NativeFunction::TypedArrayFindLastIndex
            | NativeFunction::TypedArrayLastIndexOf
            | NativeFunction::TypedArrayReduce
            | NativeFunction::TypedArrayReduceRight
            | NativeFunction::TypedArrayReverse
            | NativeFunction::TypedArraySort
            | NativeFunction::TypedArrayToReversed
            | NativeFunction::TypedArrayToSorted
            | NativeFunction::TypedArrayWith
            | NativeFunction::TypedArrayBufferGetter
            | NativeFunction::TypedArraySpecies
            | NativeFunction::TypedArrayLengthGetter
            | NativeFunction::TypedArrayByteLengthGetter
            | NativeFunction::TypedArrayByteOffsetGetter
            | NativeFunction::TypedArrayToStringTagGetter => {
                self.dispatch_typed_array_native(dom, function, receiver, arguments)
            }
            NativeFunction::UrlSearchParamsAppend
            | NativeFunction::UrlSearchParamsDelete
            | NativeFunction::UrlSearchParamsEntries
            | NativeFunction::UrlSearchParamsForEach
            | NativeFunction::UrlSearchParamsGet
            | NativeFunction::UrlSearchParamsGetAll
            | NativeFunction::UrlSearchParamsHas
            | NativeFunction::UrlSearchParamsKeys
            | NativeFunction::UrlSearchParamsSet
            | NativeFunction::UrlSearchParamsSize
            | NativeFunction::UrlSearchParamsSort
            | NativeFunction::UrlSearchParamsToString
            | NativeFunction::UrlSearchParamsValues
            | NativeFunction::UrlParse
            | NativeFunction::UrlCanParse => {
                self.dispatch_url_native(dom, function, receiver, arguments)
            }
            NativeFunction::UrlToString => {
                self.dispatch_url_native(dom, NativeFunction::UrlToString, receiver, arguments)
            }
            NativeFunction::BigIntAsIntN
            | NativeFunction::BigIntAsUintN
            | NativeFunction::BigIntToString
            | NativeFunction::BigIntToLocaleString
            | NativeFunction::BigIntValueOf => {
                self.dispatch_bigint_native(dom, function, receiver, arguments)
            }
            // Worker natives are handled at the head of the dispatch chain;
            // listing them keeps this match exhaustive.
            NativeFunction::WorkerPostMessage
            | NativeFunction::WorkerTerminate
            | NativeFunction::WorkerScopePostMessage
            | NativeFunction::WorkerScopeImportScripts
            | NativeFunction::WorkerScopeClose => {
                self.dispatch_worker_native(dom, function, receiver, arguments)
            }
        }
    }
}

/// CSSOM §"supports": the two overloads of the `CSS` namespace's static
/// `supports`, dispatched by argument count.
///
/// CSSOM declares
///
/// ```idl
/// partial interface CSS {
///   static boolean supports(DOMString property, DOMString value);
///   static boolean supports(DOMString conditionText);
/// };
/// ```
///
/// and `WebIDL` §3.6 overload resolution picks the first alternative whose
/// required-argument count the call satisfies, so two arguments select the
/// declaration form and one selects the condition form. The two forms answer
/// different questions and a hardcoded `true` answers both wrongly, which is the
/// failure `@supports` exists to prevent: an author writes
/// `@supports (backdrop-filter: blur(2px))` precisely to reach a fallback this
/// engine does not implement, and answering `true` tells the page the fallback
/// is unnecessary.
///
/// The answers come from `render-css`, which is the crate that already decides
/// whether a declaration survives a style rule, so one parser and one
/// evaluator answer both the stylesheet question and the script question.
/// The characters `encodeURI` and `encodeURIComponent` leave alone besides
/// ASCII letters and digits (ECMA-262 19.2.6.4, the `unreservedURISet` marks).
const URI_UNRESERVED_MARKS: &[u8] = b"-_.!~*'()";
/// The uppercase hexadecimal digits an escape is written with.
const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";

/// The value of one hexadecimal digit code unit.
fn hex_nibble(unit: u16) -> Option<u8> {
    u8::try_from(unit)
        .ok()
        .and_then(|byte| char::from(byte).to_digit(16))
        .and_then(|digit| u8::try_from(digit).ok())
}

/// The octet two hexadecimal digits at `start` spell, or `None`.
fn hex_byte(units: &[u16], start: usize) -> Option<u8> {
    let high = hex_nibble(*units.get(start)?)?;
    let low = hex_nibble(*units.get(start + 1)?)?;
    Some(high * 16 + low)
}

/// Append `%XX` for one octet, in uppercase hexadecimal.
fn push_percent_octet(output: &mut Vec<u16>, octet: u8) {
    output.push(u16::from(b'%'));
    output.push(u16::from(UPPER_HEX[usize::from(octet >> 4)]));
    output.push(u16::from(UPPER_HEX[usize::from(octet & 0x0F)]));
}

/// ECMA-262 B.2.1.1 `escape(string)`, over code units: a unit outside the
/// unescaped set becomes `%XX` below 256 and `%uXXXX` above it.
fn js_escape(units: &[u16]) -> JsString {
    let mut output: Vec<u16> = Vec::with_capacity(units.len());
    for &unit in units {
        if u8::try_from(unit)
            .is_ok_and(|byte| byte.is_ascii_alphanumeric() || b"@*_+-./".contains(&byte))
        {
            output.push(unit);
        } else if let Ok(octet) = u8::try_from(unit) {
            push_percent_octet(&mut output, octet);
        } else {
            output.extend([u16::from(b'%'), u16::from(b'u')]);
            for shift in [12_u32, 8, 4, 0] {
                let nibble = (unit >> shift) & 0x0F;
                output.push(u16::from(UPPER_HEX[usize::from(nibble)]));
            }
        }
    }
    JsString::from_unit_vec(output)
}

/// ECMA-262 B.2.1.2 `unescape(string)`, over code units. A malformed escape is
/// copied through, and so is every unit that is not part of one.
fn js_unescape(units: &[u16]) -> JsString {
    let percent = u16::from(b'%');
    let mut output: Vec<u16> = Vec::with_capacity(units.len());
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if unit == percent {
            if units.get(index + 1) == Some(&u16::from(b'u'))
                && let (Some(high), Some(low)) =
                    (hex_byte(units, index + 2), hex_byte(units, index + 4))
            {
                output.push(u16::from(high) << 8 | u16::from(low));
                index += 6;
                continue;
            }
            if let Some(octet) = hex_byte(units, index + 1) {
                output.push(u16::from(octet));
                index += 3;
                continue;
            }
        }
        output.push(unit);
        index += 1;
    }
    JsString::from_unit_vec(output)
}

impl JsRuntime {
    /// The ECMAScript global functions in 19.2 and Annex B that begin with
    /// `ToString`. An omitted argument is undefined. An object's conversion can
    /// throw and precedes any conversion of the optional radix.
    fn string_argument_global(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        const RESERVED: &[u8] = b";/?:@&=+$,#";
        let text = self.to_string_value(dom, arguments.first().unwrap_or(&JsValue::Undefined))?;
        match function {
            NativeFunction::GlobalParseInt => {
                let radix =
                    self.to_int32_value(dom, arguments.get(1).unwrap_or(&JsValue::Undefined))?;
                Ok(JsValue::Number(parse_int(&text.to_lossy(), radix)))
            }
            NativeFunction::GlobalParseFloat => Ok(JsValue::Number(parse_float(&text.to_lossy()))),
            NativeFunction::GlobalEscape => Ok(JsValue::String(js_escape(text.units()))),
            NativeFunction::GlobalUnescape => Ok(JsValue::String(js_unescape(text.units()))),
            NativeFunction::GlobalEncodeURI => {
                self.uri_encode(&text, RESERVED).map(JsValue::String)
            }
            NativeFunction::GlobalEncodeURIComponent => {
                self.uri_encode(&text, &[]).map(JsValue::String)
            }
            NativeFunction::GlobalDecodeURI => {
                self.uri_decode(&text, RESERVED).map(JsValue::String)
            }
            NativeFunction::GlobalDecodeURIComponent => {
                self.uri_decode(&text, &[]).map(JsValue::String)
            }
            _ => unreachable!("only globals taking a string are dispatched here"),
        }
    }

    /// ECMA-262 19.2.6.5 `Encode(string, extraUnescaped)` over code units. A
    /// lone surrogate has no UTF-8 form, so it is a `URIError`.
    fn uri_encode(&mut self, text: &JsString, extra_unescaped: &[u8]) -> Result<JsString, JsError> {
        let units = text.units();
        let mut output: Vec<u16> = Vec::with_capacity(units.len());
        let mut index = 0;
        while index < units.len() {
            let unit = units[index];
            if u8::try_from(unit).is_ok_and(|byte| {
                byte.is_ascii_alphanumeric()
                    || URI_UNRESERVED_MARKS.contains(&byte)
                    || extra_unescaped.contains(&byte)
            }) {
                output.push(unit);
                index += 1;
                continue;
            }
            let Some(character) = char::from_u32(utf16::code_point_at(units, index)) else {
                return Err(self.uri_error("URI malformed"));
            };
            index += character.len_utf16();
            let mut encoded = [0_u8; 4];
            for octet in character.encode_utf8(&mut encoded).bytes() {
                push_percent_octet(&mut output, octet);
            }
        }
        Ok(JsString::from_unit_vec(output))
    }

    /// ECMA-262 19.2.6.6 `Decode(string, preserveEscapeSet)` over code units. A
    /// unit that is not `%` is copied as it is, so a lone surrogate survives.
    fn uri_decode(&mut self, text: &JsString, preserved: &[u8]) -> Result<JsString, JsError> {
        let units = text.units();
        let mut output: Vec<u16> = Vec::with_capacity(units.len());
        let mut index = 0;
        while index < units.len() {
            if units[index] != u16::from(b'%') {
                output.push(units[index]);
                index += 1;
                continue;
            }
            let start = index;
            let Some(first) = hex_byte(units, index + 1) else {
                return Err(self.uri_error("URI malformed"));
            };
            index += 3;
            if first < 0x80 {
                if preserved.contains(&first) {
                    output.extend_from_slice(&units[start..index]);
                } else {
                    output.push(u16::from(first));
                }
                continue;
            }
            // The leading one bits count the octets of the sequence, which is
            // two to four; a continuation octet follows as `%XX` each.
            let count = first.leading_ones() as usize;
            if !(2..=4).contains(&count) {
                return Err(self.uri_error("URI malformed"));
            }
            let mut octets = [0_u8; 4];
            octets[0] = first;
            for byte in &mut octets[1..count] {
                if units.get(index) != Some(&u16::from(b'%')) {
                    return Err(self.uri_error("URI malformed"));
                }
                let Some(octet) = hex_byte(units, index + 1) else {
                    return Err(self.uri_error("URI malformed"));
                };
                *byte = octet;
                index += 3;
            }
            // Only a valid UTF-8 sequence names a code point; an encoded
            // surrogate, an overlong form and a value above U+10FFFF are not one.
            let Ok(decoded) = std::str::from_utf8(&octets[..count]) else {
                return Err(self.uri_error("URI malformed"));
            };
            output.extend(decoded.encode_utf16());
        }
        Ok(JsString::from_unit_vec(output))
    }
}

impl JsRuntime {
    /// `performance.mark(name)`: a `PerformanceEntry` with the mark's start
    /// time. The entry is both returned and retained for `getEntries*`.
    fn performance_mark(&mut self, arguments: &[JsValue]) -> Result<JsValue, JsError> {
        let name = required_argument(arguments, 0, "mark")?
            .to_js_string()
            .to_lossy();
        let entry = self.create_performance_entry(&name, "mark", Self::monotonic_now_ms())?;
        self.performance_entries.push(entry);
        Ok(JsValue::Object(entry))
    }

    /// `performance.measure(name, startMark?, endMark?)`. The runtime has no
    /// long-task timeline; the entry records the current time and a zero
    /// duration, which is what most feature-detection call sites read.
    fn performance_measure(&mut self, arguments: &[JsValue]) -> Result<JsValue, JsError> {
        let name = required_argument(arguments, 0, "measure")?
            .to_js_string()
            .to_lossy();
        let entry = self.create_performance_entry(&name, "measure", Self::monotonic_now_ms())?;
        self.performance_entries.push(entry);
        Ok(JsValue::Object(entry))
    }

    fn create_performance_entry(
        &mut self,
        name: &str,
        entry_type: &str,
        start_time: f64,
    ) -> Result<ObjectId, JsError> {
        self.ensure_heap_capacity(1)?;
        let entry = self.realm.create_ordinary_object();
        for (key, value) in [
            ("name", JsValue::String((name.to_owned()).into())),
            ("entryType", JsValue::String((entry_type.to_owned()).into())),
            ("startTime", JsValue::Number(start_time)),
            ("duration", JsValue::Number(0.0)),
        ] {
            self.realm.set_property(entry, key.to_owned(), value);
        }
        Ok(entry)
    }

    fn performance_clear_entries(&mut self, entry_type: &str) {
        self.performance_entries.retain(|entry| {
            self.realm
                .get_property(*entry, "entryType")
                .map(|value| value.to_js_string().to_lossy())
                .as_deref()
                != Some(entry_type)
        });
    }

    fn performance_entries(
        &mut self,
        entry_type: Option<&str>,
        name: Option<&str>,
    ) -> Result<JsValue, JsError> {
        let mut values = Vec::new();
        for entry in &self.performance_entries {
            let matches = |key: &str, expected: Option<&str>| match expected {
                None => true,
                Some(expected) => {
                    self.realm
                        .get_property(*entry, key)
                        .map(|value| value.to_js_string().to_lossy())
                        .as_deref()
                        == Some(expected)
                }
            };
            if matches("entryType", entry_type) && matches("name", name) {
                values.push(JsValue::Object(*entry));
            }
        }
        Ok(JsValue::Object(self.create_array_from_values(&values)?))
    }
}

fn css_supports(arguments: &[JsValue]) -> Result<JsValue, JsError> {
    let first = required_argument(arguments, 0, "CSS.supports")?;
    if let Some(second) = arguments.get(1) {
        return Ok(JsValue::Boolean(
            render_css::supports::supports_declaration(
                &first.to_js_string().to_lossy(),
                &second.to_js_string().to_lossy(),
            ),
        ));
    }
    Ok(JsValue::Boolean(
        render_css::supports::supports_condition_text(&(first.to_js_string()).to_lossy()),
    ))
}

impl JsRuntime {
    /// CSSOM View §4.1 `window.scrollTo`, `window.scrollBy` and `window.scroll`.
    ///
    /// Accepts both the two-coordinate form and a `ScrollToOptions` object.
    /// Omitted coordinates keep their current value; relative scrolls add the
    /// requested delta. The runtime records the absolute target for the
    /// embedding and updates its viewport snapshot in the same turn.
    fn window_scroll(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        function: NativeFunction,
    ) -> Result<JsValue, JsError> {
        let relative = function == NativeFunction::WindowScrollBy;
        let mut requested_x = None;
        let mut requested_y = None;
        if let Some(JsValue::Object(options)) = arguments.first() {
            if let Some(value) = self.realm.get_property(*options, "left")
                && !matches!(value, JsValue::Undefined)
            {
                requested_x = Some(self.to_number_value(dom, &value)?);
            }
            if let Some(value) = self.realm.get_property(*options, "top")
                && !matches!(value, JsValue::Undefined)
            {
                requested_y = Some(self.to_number_value(dom, &value)?);
            }
        } else {
            if let Some(value) = arguments.first()
                && !matches!(value, JsValue::Undefined | JsValue::Null)
            {
                requested_x = Some(self.to_number_value(dom, value)?);
            }
            if let Some(value) = arguments.get(1)
                && !matches!(value, JsValue::Undefined | JsValue::Null)
            {
                requested_y = Some(self.to_number_value(dom, value)?);
            }
        }
        let current_x = f64::from(self.viewport.x);
        let current_y = f64::from(self.viewport.y);
        let (x, y) = if relative {
            (
                current_x + requested_x.unwrap_or(0.0),
                current_y + requested_y.unwrap_or(0.0),
            )
        } else {
            (
                requested_x.unwrap_or(current_x),
                requested_y.unwrap_or(current_y),
            )
        };
        self.record_bounded_root_scroll_position(dom, x, y);
        Ok(JsValue::Undefined)
    }

    /// Synchronous root scrolling uses the same fresh layout metrics that
    /// CSSOM reads use. A caller without a geometry host/complete snapshot
    /// keeps the embedding's existing request-clamping fallback. Never use a
    /// stale extent after a DOM/style change to reject a legitimate request.
    fn record_bounded_root_scroll_position(&mut self, dom: &Dom, mut x: f64, mut y: f64) {
        self.ensure_element_geometry(dom);
        if self.element_geometry_revision == Some(dom.revision()) {
            let root = dom.children(dom.document()).and_then(|children| {
                children
                    .iter()
                    .copied()
                    .find(|id| matches!(dom.node(*id).map(Node::kind), Some(NodeKind::Element(_))))
            });
            if let Some(metrics) = root.and_then(|node| self.element_metrics.get(&node.as_u64())) {
                if x.is_finite() {
                    x = x.min(f64::from(
                        (metrics.scroll_width - metrics.client_width).max(0.0),
                    ));
                }
                if y.is_finite() {
                    y = y.min(f64::from(
                        (metrics.scroll_height - metrics.client_height).max(0.0),
                    ));
                }
            }
        }
        self.record_scroll_position(x, y);
    }

    /// CSSOM View §4.7 `Element.prototype.scrollIntoView`: scroll the element
    /// into the viewport honouring `{block: start|center|end|nearest}`. The
    /// inline axis is left unchanged because the document scrollport model
    /// currently scrolls vertically.
    fn scroll_into_view(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_node(receiver)?;
        self.ensure_element_geometry(dom);
        let Some(rect) = self.element_geometry.get(&node.as_u64()).copied() else {
            return Ok(JsValue::Undefined);
        };
        let mut block = "start".to_owned();
        if let Some(JsValue::Object(options)) = arguments.first()
            && let Some(value) = self.realm.get_property(*options, "block")
            && !matches!(value, JsValue::Undefined | JsValue::Null)
        {
            block = value.to_js_string().to_lossy();
        }
        let viewport_y = f64::from(self.viewport.y);
        let viewport_height = f64::from(self.viewport.height);
        let top = f64::from(rect.y);
        let bottom = top + f64::from(rect.height);
        let target_y = match block.as_str() {
            "center" => top + (bottom - top) / 2.0 - viewport_height / 2.0,
            "end" => bottom - viewport_height,
            "nearest" => {
                if top < viewport_y {
                    top
                } else if bottom > viewport_y + viewport_height {
                    bottom - viewport_height
                } else {
                    viewport_y
                }
            }
            _ => top,
        };
        self.record_bounded_root_scroll_position(dom, f64::from(self.viewport.x), target_y);
        Ok(JsValue::Undefined)
    }

    /// Format `console.*` arguments the way engines join them: one space
    /// between arguments, objects through their string coercion.
    pub(in crate::runtime) fn console_write(
        &mut self,
        function: NativeFunction,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let level = match function {
            NativeFunction::ConsoleDebug => ConsoleLevel::Debug,
            NativeFunction::ConsoleError => ConsoleLevel::Error,
            NativeFunction::ConsoleInfo => ConsoleLevel::Info,
            NativeFunction::ConsoleLog => ConsoleLevel::Log,
            NativeFunction::ConsoleWarn => ConsoleLevel::Warn,
            _ => return Err(JsError::type_error("incompatible console method receiver")),
        };
        let text = arguments
            .iter()
            .map(|value| value.to_js_string().to_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        if self.console_messages.len() >= MAX_BUFFERED_CONSOLE_MESSAGES {
            self.console_messages.remove(0);
        }
        self.console_messages.push(ConsoleMessage { level, text });
        Ok(JsValue::Undefined)
    }
}

/// Web Crypto §3.1.2 `SubtleCrypto.digest` over the four standard hash
/// functions. The prelude has already validated the name, so the fallthrough
/// only guards an embedder calling the host hook directly.
fn digest_bytes(algorithm: &str, bytes: &[u8]) -> Result<Vec<u8>, JsError> {
    match algorithm.to_ascii_uppercase().as_str() {
        "SHA-1" => Ok(sha1::Sha1::digest(bytes).to_vec()),
        "SHA-256" => Ok(sha2::Sha256::digest(bytes).to_vec()),
        "SHA-384" => Ok(sha2::Sha384::digest(bytes).to_vec()),
        "SHA-512" => Ok(sha2::Sha512::digest(bytes).to_vec()),
        _ => Err(JsError::dom(format!(
            "unrecognized digest algorithm {algorithm:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::css_supports;
    use crate::JsValue;

    fn supports(arguments: &[&str]) -> String {
        let values: Vec<JsValue> = arguments
            .iter()
            .map(|argument| JsValue::String((*argument).into()))
            .collect();
        css_supports(&values)
            .expect("CSS.supports should answer")
            .to_js_string()
            .to_lossy()
    }

    /// `CSS.supports` was a hardcoded `true`, which is the failure
    /// `@supports` exists to prevent. The decisive assertion is the *false*
    /// side: a query for a feature this engine does not implement has to answer
    /// `false`, because that is the answer that makes an author's fallback apply.
    /// A test that only asserted the `true` side would pass against the stub.
    #[test]
    fn css_supports_answers_false_for_a_feature_the_engine_lacks() {
        assert_eq!(supports(&["backdrop-filter", "blur(2px)"]), "false");
        assert_eq!(supports(&["(backdrop-filter: blur(2px))"]), "false");
        assert_eq!(supports(&["(text-overflow: ellipsis)"]), "false");
        assert_eq!(supports(&["(-moz-box-shadow: 0 0 2px black)"]), "false");
        // A feature no specification defines.
        assert_eq!(supports(&["(nonesuch-property: 1)"]), "false");
        // A named condition this engine does not define, and a general-enclosed
        // one, are both `false` rather than an error: CSS Conditional Rules 3 §6
        // fixes that production at false precisely so new syntax does not
        // invalidate too much of a condition.
        assert_eq!(supports(&["(some-named-condition)"]), "false");
        assert_eq!(supports(&["(some future feature)"]), "false");
    }

    /// The `true` side, and the part of it that is a capability claim: a
    /// declaration the engine's own cascade accepts is a declaration it supports,
    /// because the answer comes from `render-css`'s declaration oracle rather
    /// than from a list.
    #[test]
    fn css_supports_answers_from_the_cascade_for_the_true_side_too() {
        assert_eq!(supports(&["display", "grid"]), "true");
        assert_eq!(supports(&["display", "flex"]), "true");
        assert_eq!(supports(&["(display: grid)"]), "true");
        assert_eq!(supports(&["(color: rgb(1, 2, 3))"]), "true");
        // `font-family` has metadata and layout reads it, so the declaration
        // is supported even though no grammar validates the value.
        assert_eq!(supports(&["(font-family: Arial)"]), "true");
        // A shorthand is the conjunction over its longhands, so `font` is
        // unsupported for exactly that reason.
        assert_eq!(supports(&["(font: 12px/1.5 Arial)"]), "false");
    }

    /// CSS Conditional Rules 3 §7.5's two overloads and the wrapped retry, which
    /// is a second parse and not the first answer reused.
    #[test]
    fn css_supports_keeps_the_sevenths_five_wrapped_retry_and_overload_split() {
        // The retry: bare `display: grid` is not a `<supports-condition>`, and
        // wrapping it in parentheses is.
        assert_eq!(supports(&["display: grid"]), "true");
        assert_eq!(supports(&["(display: grid)"]), "true");
        // `not (display: grid)` is false, and wrapping it does not make it true.
        assert_eq!(supports(&["not (display: grid)"]), "false");
        assert_eq!(supports(&["not (backdrop-filter: blur(2px))"]), "true");
        // The two-argument form is the declaration one even when the text looks
        // like a condition, because WebIDL §3.6 picks the first overload the
        // argument count satisfies.
        assert_eq!(supports(&["display: grid", ""]), "false");
        assert_eq!(supports(&["display", "grid"]), "true");
        // `@font-face` is evaluated by render-core's font discovery; `@page`
        // is still undecidable, and an undecidable condition is not true. The
        // retry does not make it true either.
        assert_eq!(supports(&["at-rule(@font-face)"]), "true");
        assert_eq!(supports(&["at-rule(@page)"]), "false");
        assert_eq!(supports(&["at-rule(@media)"]), "true");
    }
}
