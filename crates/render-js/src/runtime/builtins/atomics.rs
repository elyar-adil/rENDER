//! The `Atomics` namespace object (ECMA-262 25.4).
//!
//! Shared storage uses sequentially consistent atomic words. Wait and notify
//! share a location-keyed FIFO across independently executing agents; promises
//! remain local to the agent that created them.

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::types::{
    AtomicsWaiter, JsMicrotask, PromiseCapability, TimerKind, TimerRequest,
};
use crate::shared_memory::{SharedWaiter, WaitRegistration, WaitStatus};
use crate::value::{AtomicsOp, NativeFunction, RmwOp, TypedArrayKind, TypedBuffer};
use render_dom::Dom;

/// The longest delay a single `waitAsync` timeout timer carries. Longer waits
/// re-arm at the largest delay the timer queue's `WebIDL` `long` allows.
const MAX_WAIT_TIMER_MS: f64 = 2_147_483_647.0;

/// `2^64`, the modulus of an element's bits: every operand is taken modulo it.
const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;

/// A typed array that passed `ValidateIntegerTypedArray` (ECMA-262 25.4.3.1): the
/// `taRecord` an operation works on, with the element count it had when it was
/// validated.
struct Target {
    receiver: ObjectId,
    kind: TypedArrayKind,
    buffer: TypedBuffer,
    /// The element offset of the view in its buffer.
    start: usize,
    /// The element count when the array was validated.
    length: usize,
}

impl Target {
    /// The byte offset in the buffer of element `index` of the view.
    fn byte_index(&self, index: usize) -> usize {
        (self.start + index) * self.kind.element_size()
    }
}

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_atomics_native(
        &mut self,
        dom: &mut Dom,
        operation: AtomicsOp,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match operation {
            AtomicsOp::ReadModifyWrite(op) => self.atomics_read_modify_write(dom, op, arguments),
            AtomicsOp::CompareExchange => self.atomics_compare_exchange(dom, arguments),
            AtomicsOp::IsLockFree => self.atomics_is_lock_free(dom, arguments),
            AtomicsOp::Load => self.atomics_load(dom, arguments),
            AtomicsOp::Store => self.atomics_store(dom, arguments),
            AtomicsOp::Notify => self.atomics_notify(dom, arguments),
            AtomicsOp::Pause => {
                // ECMA-262 25.4.12: hint to the CPU that the current code is
                // spin-waiting; no observable result besides timing.
                std::hint::spin_loop();
                Ok(JsValue::Undefined)
            }
            AtomicsOp::Wait => self.atomics_wait(dom, arguments, false),
            AtomicsOp::WaitAsync => self.atomics_wait(dom, arguments, true),
            AtomicsOp::WaitAsyncTimeout => {
                self.atomics_wait_async_timeout(arguments)?;
                Ok(JsValue::Undefined)
            }
        }
    }

    /// `ValidateIntegerTypedArray(typedArray, waitable, accessMode)` (ECMA-262
    /// 25.4.3.1): the argument must be a typed array in bounds of a live buffer,
    /// of an integer element type, or of `Int32` or `BigInt64` when `waitable`.
    /// `write` adds the immutable-arraybuffer proposal's access-mode check before
    /// any argument coercion.
    fn atomics_target(
        &self,
        value: Option<&JsValue>,
        waitable: bool,
        write: bool,
    ) -> Result<Target, JsError> {
        let Some(JsValue::Object(receiver)) = value else {
            return Err(JsError::type_error(
                "Atomics requires an integer typed array",
            ));
        };
        let (kind, buffer, start, length) = self.typed_array_host(*receiver)?;
        if write {
            buffer.ensure_mutable()?;
        }
        let accepted = if waitable {
            matches!(kind, TypedArrayKind::Int32 | TypedArrayKind::BigInt64)
        } else {
            !matches!(
                kind,
                TypedArrayKind::Uint8Clamped
                    | TypedArrayKind::Float16
                    | TypedArrayKind::Float32
                    | TypedArrayKind::Float64
            )
        };
        if !accepted {
            return Err(JsError::type_error(
                "Atomics does not operate on this typed array's element type",
            ));
        }
        Ok(Target {
            receiver: *receiver,
            kind,
            buffer,
            start,
            length,
        })
    }

    /// `ValidateAtomicAccess(taRecord, requestIndex)` (ECMA-262 25.4.3.2): the
    /// element index after `ToIndex`. The length is the one `target` was validated
    /// with, read before the index is coerced, so a coercion that shrinks the
    /// buffer is caught afterwards by [`Self::atomics_revalidate`].
    fn atomics_index(
        &mut self,
        dom: &mut Dom,
        target: &Target,
        value: Option<&JsValue>,
    ) -> Result<usize, JsError> {
        let index = match value {
            Some(value) => self.typed_index(dom, value)?,
            None => 0,
        };
        if index >= target.length {
            return Err(self.range_error("Atomics index is out of range of the typed array"));
        }
        Ok(index)
    }

    /// `RevalidateAtomicAccess` (ECMA-262 25.4.3.3): after a coercion that may run
    /// user code, the array must still be in bounds (else a `TypeError`), and the
    /// element must still exist (else a `RangeError`).
    fn atomics_revalidate(&mut self, target: &Target, index: usize) -> Result<(), JsError> {
        let (_, _, _, current) = self.typed_array_parts(target.receiver)?;
        let Some(current) = current else {
            return Err(JsError::type_error(
                "Atomics operation on a typed array that is out of bounds of its ArrayBuffer",
            ));
        };
        if index >= current {
            return Err(self.range_error("Atomics index is out of range of the typed array"));
        }
        Ok(())
    }

    /// The operand of a write, converted for the element type: `ToBigInt` for the
    /// `BigInt` kinds and `ToIntegerOrInfinity` for the rest (ECMA-262 25.4.3.17
    /// `AtomicReadModifyWrite`, 25.4.5 `compareExchange` and 25.4.12 `store`).
    fn atomics_operand(
        &mut self,
        dom: &mut Dom,
        kind: TypedArrayKind,
        value: Option<&JsValue>,
    ) -> Result<JsValue, JsError> {
        let value = value.cloned().unwrap_or(JsValue::Undefined);
        if kind.is_bigint() {
            Ok(JsValue::BigInt(self.to_bigint_value(dom, &value)?))
        } else {
            Ok(JsValue::Number(self.to_integer_value(dom, &value)?))
        }
    }

    /// `Atomics.add`, `and`, `exchange`, `or`, `sub` and `xor` (ECMA-262 25.4.3.17
    /// `AtomicReadModifyWrite`). The result is the element as it was read.
    fn atomics_read_modify_write(
        &mut self,
        dom: &mut Dom,
        op: RmwOp,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.atomics_target(arguments.first(), false, true)?;
        let index = self.atomics_index(dom, &target, arguments.get(1))?;
        let operand = self.atomics_operand(dom, target.kind, arguments.get(2))?;
        self.atomics_revalidate(&target, index)?;
        let size = target.kind.element_size();
        let byte_index = target.byte_index(index);
        let bits = operand_bits(&operand);
        let old = target
            .buffer
            .atomic_update(byte_index, size, |old| combine(op, old, bits))?;
        Ok(element_value(target.kind, old))
    }

    /// `Atomics.compareExchange` (ECMA-262 25.4.5): the expected value is compared
    /// with the stored bytes, after converting to the element type, so `-1` matches
    /// a stored `255` in a `Uint8Array`. The result is the element as it was read.
    fn atomics_compare_exchange(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.atomics_target(arguments.first(), false, true)?;
        let index = self.atomics_index(dom, &target, arguments.get(1))?;
        let expected = self.atomics_operand(dom, target.kind, arguments.get(2))?;
        let replacement = self.atomics_operand(dom, target.kind, arguments.get(3))?;
        self.atomics_revalidate(&target, index)?;
        let size = target.kind.element_size();
        let byte_index = target.byte_index(index);
        let expected = operand_bits(&expected) & element_mask(size);
        let replacement = operand_bits(&replacement);
        let old = target.buffer.atomic_update(byte_index, size, |old| {
            if old == expected { replacement } else { old }
        })?;
        Ok(element_value(target.kind, old))
    }

    /// Naturally aligned 1/2/4/8-byte accesses use atomic u64 loads or CAS
    /// without locks, even between agents (ECMA-262 25.4.8).
    fn atomics_is_lock_free(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let size = match arguments.first() {
            Some(value) => self.to_integer_value(dom, value)?,
            None => 0.0,
        };
        Ok(JsValue::Boolean([1.0, 2.0, 4.0, 8.0].contains(&size)))
    }

    /// `Atomics.load(typedArray, index)` (ECMA-262 25.4.6).
    fn atomics_load(&mut self, dom: &mut Dom, arguments: &[JsValue]) -> Result<JsValue, JsError> {
        let target = self.atomics_target(arguments.first(), false, false)?;
        let index = self.atomics_index(dom, &target, arguments.get(1))?;
        self.atomics_revalidate(&target, index)?;
        let size = target.kind.element_size();
        let bits = read_bits(&target.buffer, target.byte_index(index), size)?;
        Ok(element_value(target.kind, bits))
    }

    /// `Atomics.store(typedArray, index, value)` (ECMA-262 25.4.12). The result is
    /// the converted operand, not the wrapped element value.
    fn atomics_store(&mut self, dom: &mut Dom, arguments: &[JsValue]) -> Result<JsValue, JsError> {
        let target = self.atomics_target(arguments.first(), false, true)?;
        let index = self.atomics_index(dom, &target, arguments.get(1))?;
        let operand = self.atomics_operand(dom, target.kind, arguments.get(2))?;
        self.atomics_revalidate(&target, index)?;
        let size = target.kind.element_size();
        write_bits(
            &target.buffer,
            target.byte_index(index),
            size,
            operand_bits(&operand),
        );
        Ok(match operand {
            // Adding `+0` turns `-0` into `+0`, as the spec's `ToIntegerOrInfinity`
            // result does (25.4.12 step 3).
            JsValue::Number(number) => JsValue::Number(number + 0.0),
            other => other,
        })
    }

    /// `Atomics.notify(typedArray, index[, count])` (ECMA-262 25.4.15). A
    /// non-shared buffer has no waiters, so it answers 0 once the arguments are
    /// valid.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "count is nonnegative, conversion saturates at usize::MAX, and waiter counts stay far below 2^53"
    )]
    fn atomics_notify(&mut self, dom: &mut Dom, arguments: &[JsValue]) -> Result<JsValue, JsError> {
        let target = self.atomics_target(arguments.first(), true, false)?;
        let index = self.atomics_index(dom, &target, arguments.get(1))?;
        // The count is coerced before the buffer is checked (25.4.15 steps 3 to 6).
        let count = match arguments.get(2) {
            None | Some(JsValue::Undefined) => f64::INFINITY,
            Some(value) => self.to_integer_value(dom, value)?.max(0.0),
        };
        if !target.buffer.is_shared() {
            return Ok(JsValue::Number(0.0));
        }
        let shared = target.buffer.shared_handle().expect("shared target");
        let woken = shared.notify(target.byte_index(index), count as usize);
        self.poll_atomics_waiters();
        Ok(JsValue::Number(woken as f64))
    }

    /// `Atomics.wait` and `Atomics.waitAsync` (ECMA-262 25.4.3.14 `DoWait`), with
    /// the checks and conversions in the spec's order. A blocking wait answers a
    /// string; an asynchronous one answers a result object.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a finite timeout is non-negative, and the sleep saturates at u64::MAX milliseconds"
    )]
    fn atomics_wait(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        asynchronous: bool,
    ) -> Result<JsValue, JsError> {
        let target = self.atomics_target(arguments.first(), true, false)?;
        if !target.buffer.is_shared() {
            return Err(JsError::type_error(
                "Atomics.wait and Atomics.waitAsync require a SharedArrayBuffer",
            ));
        }
        let index = self.atomics_index(dom, &target, arguments.get(1))?;
        let expected = self.atomics_operand(dom, target.kind, arguments.get(2))?;
        let timeout = match arguments.get(3) {
            Some(value) => self.to_number_value(dom, value)?,
            None => f64::NAN,
        };
        let timeout = wait_timeout(timeout);
        if !asynchronous && !self.agent_can_suspend {
            return Err(JsError::type_error(
                "Atomics.wait cannot suspend this agent",
            ));
        }
        let size = target.kind.element_size();
        let byte_index = target.byte_index(index);
        let expected = operand_bits(&expected) & element_mask(size);
        let handle = target.buffer.shared_handle().expect("shared target");
        match handle.register_wait(byte_index, size, expected, timeout) {
            WaitRegistration::NotEqual => self.atomics_wait_result(asynchronous, "not-equal"),
            WaitRegistration::TimedOut => self.atomics_wait_result(asynchronous, "timed-out"),
            WaitRegistration::Waiting(waiter) if asynchronous => {
                self.add_atomics_waiter(waiter, timeout)
            }
            WaitRegistration::Waiting(waiter) => {
                let status = waiter
                    .wait(self.agent_stop.as_deref())
                    .ok_or_else(|| JsError::resource("embedding terminated the waiting agent"))?;
                self.atomics_wait_result(
                    false,
                    if status == WaitStatus::Notified {
                        "ok"
                    } else {
                        "timed-out"
                    },
                )
            }
        }
    }

    /// The answer of a wait that does not suspend: the string for `wait`, or a
    /// result object whose `async` is false for `waitAsync`.
    fn atomics_wait_result(
        &mut self,
        asynchronous: bool,
        outcome: &str,
    ) -> Result<JsValue, JsError> {
        if !asynchronous {
            return Ok(JsValue::String((outcome.to_owned()).into()));
        }
        self.ensure_heap_capacity(1)?;
        let result =
            self.atomics_result_object(false, JsValue::String((outcome.to_owned()).into()));
        Ok(JsValue::Object(result))
    }

    /// The `{ async, value }` result object of `waitAsync` (ECMA-262 25.4.3.14).
    /// The caller has reserved the heap space for it.
    fn atomics_result_object(&mut self, is_async: bool, value: JsValue) -> ObjectId {
        let result = self.realm.create_ordinary_object();
        self.realm
            .set_property(result, "async".to_owned(), JsValue::Boolean(is_async));
        self.realm.set_property(result, "value".to_owned(), value);
        result
    }

    /// `AddWaiter` for an asynchronous wait that must suspend (ECMA-262 25.4.3.14):
    /// the promise the result settles, and a timeout timer when the wait is finite.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "waiter and timer ids are small positive integers, exact as f64"
    )]
    fn add_atomics_waiter(
        &mut self,
        shared_waiter: SharedWaiter,
        timeout: f64,
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(3)?;
        let (promise, promise_object) = self.create_promise_record()?;
        let id = self.next_atomics_waiter_id;
        self.next_atomics_waiter_id += 1;
        let timer = if timeout.is_finite() {
            let callback = self
                .realm
                .native_object(NativeFunction::Atomics(AtomicsOp::WaitAsyncTimeout));
            let delay = timeout.min(MAX_WAIT_TIMER_MS);
            let arguments = vec![JsValue::Number(id as f64)];
            let timer_id =
                self.register_timer_entry(callback, delay, TimerKind::Timeout, arguments);
            Some(timer_id as u64)
        } else {
            None
        };
        self.atomics_waiters.push(AtomicsWaiter {
            id,
            shared_waiter,
            promise,
            promise_object,
            timer,
            timer_recheck: timeout > MAX_WAIT_TIMER_MS && timeout.is_finite(),
        });
        let result = self.atomics_result_object(true, JsValue::Object(promise_object));
        Ok(JsValue::Object(result))
    }

    /// The timeout job of an `Atomics.waitAsync` waiter (ECMA-262 25.4.3.14). A
    /// waiter that is still waiting times out; one notified first has already left
    /// the list, so the job does nothing.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the id was written from a waiter id, a positive integer"
    )]
    fn atomics_wait_async_timeout(&mut self, arguments: &[JsValue]) -> Result<(), JsError> {
        let Some(JsValue::Number(id)) = arguments.first() else {
            return Ok(());
        };
        let id = *id as u64;
        if let Some(position) = self
            .atomics_waiters
            .iter()
            .position(|waiter| waiter.id == id)
        {
            let waiter = &self.atomics_waiters[position];
            if waiter.timer_recheck && waiter.shared_waiter.completion().is_none() {
                let remaining = waiter.shared_waiter.remaining_timeout_ms();
                self.ensure_heap_capacity(1)?;
                let callback = self
                    .realm
                    .native_object(NativeFunction::Atomics(AtomicsOp::WaitAsyncTimeout));
                let delay = remaining.min(MAX_WAIT_TIMER_MS);
                let timer = self.register_timer_entry(
                    callback,
                    delay,
                    TimerKind::Timeout,
                    arguments.to_vec(),
                );
                let waiter = &mut self.atomics_waiters[position];
                waiter.timer = Some(timer as u64);
                waiter.timer_recheck = remaining > MAX_WAIT_TIMER_MS;
            } else {
                waiter.shared_waiter.timeout();
            }
        }
        self.poll_atomics_waiters();
        Ok(())
    }

    /// Harvest cross-agent notifications on this agent's event-loop checkpoint.
    pub(in crate::runtime) fn poll_atomics_waiters(&mut self) {
        let mut completed = Vec::new();
        let mut position = 0;
        while position < self.atomics_waiters.len() {
            if let Some((status, order)) = self.atomics_waiters[position].shared_waiter.completion()
            {
                let waiter = self.atomics_waiters.remove(position);
                completed.push((order, status, waiter));
            } else {
                position += 1;
            }
        }
        completed.sort_unstable_by_key(|(order, _, _)| *order);
        for (_, status, waiter) in completed {
            let outcome = if status == WaitStatus::Notified {
                "ok"
            } else {
                "timed-out"
            };
            self.finish_atomics_waiter(&waiter, outcome);
        }
    }

    /// Settle a waiter's promise with `outcome` through a promise job, and cancel its
    /// timeout if that timer is still scheduled (ECMA-262 25.4.3.14
    /// `EnqueueResolveInAgentJob`).
    fn finish_atomics_waiter(&mut self, waiter: &AtomicsWaiter, outcome: &str) {
        if let Some(timer) = waiter.timer
            && self.timers.remove(&timer).is_some()
        {
            self.pending_timer_requests
                .push(TimerRequest::Cancel { id: timer });
        }
        // A reaction with no handler passes its argument to the capability, which
        // is the resolution the spec's job performs.
        self.pending_microtasks.push(JsMicrotask::PromiseReaction {
            handler: None,
            argument: JsValue::String((outcome.to_owned()).into()),
            fulfilled: true,
            capability: Some(PromiseCapability::Record {
                promise: waiter.promise,
                object: waiter.promise_object,
            }),
        });
    }
}

/// The timeout `t` of a wait (ECMA-262 25.4.3.14 step 9): NaN waits forever, a
/// negative timeout does not wait, and anything else is its own value.
fn wait_timeout(number: f64) -> f64 {
    if number.is_nan() {
        f64::INFINITY
    } else {
        number.max(0.0)
    }
}

/// The bits an operand takes in an element of any integer kind: its value modulo
/// 2^64, whose low bytes are the element's (ECMA-262 7.1.10 through 7.1.16).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the remainder of a finite integer modulo 2^64 is a non-negative integer below 2^64"
)]
fn operand_bits(operand: &JsValue) -> u64 {
    match operand {
        JsValue::BigInt(value) => {
            let mut bytes = [0_u8; 8];
            TypedArrayKind::store_bigint(value, &mut bytes);
            u64::from_le_bytes(bytes)
        }
        // `%` is an exact fmod, so the remainder is exact and below 2^64 in
        // magnitude, and so converts to `u64` without loss. A negative remainder is
        // negated in integer arithmetic: `2^64 - magnitude` is not a double in
        // general, so adding the modulus in floating point would round it.
        JsValue::Number(number) if number.is_finite() => {
            let remainder = number.trunc() % TWO_POW_64;
            let magnitude = remainder.abs() as u64;
            if remainder < 0.0 {
                magnitude.wrapping_neg()
            } else {
                magnitude
            }
        }
        _ => 0,
    }
}

/// The mask of the low `size` bytes of a 64-bit value.
fn element_mask(size: usize) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1_u64 << (8 * size)) - 1
    }
}

/// The bits a read-modify-write stores, from the element's previous bits and the
/// operand's (ECMA-262 25.4.3.17). Only the element's low bytes are written, so a
/// carry past them is dropped.
fn combine(op: RmwOp, old: u64, operand: u64) -> u64 {
    match op {
        RmwOp::Add => old.wrapping_add(operand),
        RmwOp::And => old & operand,
        RmwOp::Exchange => operand,
        RmwOp::Or => old | operand,
        RmwOp::Sub => old.wrapping_sub(operand),
        RmwOp::Xor => old ^ operand,
    }
}

/// The `size` bytes at `byte_index` of the buffer, as the little-endian integer
/// they spell. The caller has validated the range.
fn read_bits(buffer: &TypedBuffer, byte_index: usize, size: usize) -> Result<u64, JsError> {
    buffer.atomic_load(byte_index, size)
}

/// Store the low `size` bytes of `bits` at `byte_index` of the buffer.
fn write_bits(buffer: &TypedBuffer, byte_index: usize, size: usize, bits: u64) {
    buffer.write_bytes(byte_index, &bits.to_le_bytes()[..size]);
}

/// The value an element with these bits reads as (ECMA-262 25.1.3.13
/// `RawBytesToNumeric`): a Number, or a `BigInt` for the `BigInt` kinds.
fn element_value(kind: TypedArrayKind, bits: u64) -> JsValue {
    let bytes = bits.to_le_bytes();
    if kind.is_bigint() {
        JsValue::BigInt(kind.load_bigint(&bytes))
    } else {
        JsValue::Number(kind.load(&bytes))
    }
}
