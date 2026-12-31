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

use std::fmt::Write as _;

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::regex::MatchRanges;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::object::PropertyName;
use crate::runtime::types::RegexRecord;
use crate::utf16;
use crate::utf16::JsString;
use crate::value::ObjectHost;
use crate::value::{NativeFunction, RegExpAccessor, RegExpStaticProperty};
use render_dom::Dom;

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_regexp_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::RegExpExec => self.regexp_exec(dom, receiver, arguments),
            NativeFunction::RegExpTest => self.regexp_test(dom, receiver, arguments),
            NativeFunction::RegExpToString => self.regexp_to_string(dom, receiver),
            NativeFunction::RegExpCompile => self.regexp_compile(dom, receiver, arguments),
            NativeFunction::RegExpAccessor(accessor) => {
                self.regexp_accessor(dom, receiver, accessor)
            }
            NativeFunction::RegExpStatic(property) => {
                self.require_regexp_static_receiver(receiver)?;
                Ok(self.regexp_static(property))
            }
            NativeFunction::RegExpStaticSetter(property) => {
                self.require_regexp_static_receiver(receiver)?;
                self.regexp_static_setter(dom, property, arguments)
            }
            NativeFunction::RegExpSymbolMatch
            | NativeFunction::RegExpSymbolMatchAll
            | NativeFunction::RegExpSymbolReplace
            | NativeFunction::RegExpSymbolSearch
            | NativeFunction::RegExpSymbolSplit => {
                self.regexp_symbol_method(dom, function, &JsValue::Object(receiver), arguments)
            }
            NativeFunction::RegExpStringIteratorNext => {
                self.regexp_string_iterator_next(dom, receiver)
            }
            NativeFunction::RegExpEscape => Self::regexp_escape(arguments),
            NativeFunction::RegExpSpecies => Ok(JsValue::Object(receiver)),
            other => self.dispatch_object_native(dom, other, receiver, arguments),
        }
    }
}

impl JsRuntime {
    /// Compile `pattern` with `flags`, through the bounded compile cache.
    fn compile_regex(&mut self, pattern: &JsString, flags: &str) -> Result<RegexRecord, JsError> {
        let key = (pattern.to_key(), flags.to_owned());
        let compiled = if let Some(compiled) = self.regex_cache.get(&key) {
            std::rc::Rc::clone(compiled)
        } else {
            let compiled =
                std::rc::Rc::new(crate::regex::compile(pattern, flags).map_err(|error| {
                    JsError::syntax(
                        format!("invalid regular expression /{pattern}/{flags}: {error}"),
                        0,
                    )
                })?);
            // A page that builds patterns from data must not grow the cache
            // without bound, so it starts over once it is full.
            if self.regex_cache.len() >= 256 {
                self.regex_cache.clear();
            }
            self.regex_cache.insert(key, std::rc::Rc::clone(&compiled));
            compiled
        };
        Ok(RegexRecord {
            compiled,
            legacy: true,
        })
    }

    /// Compile `pattern` with `flags` and allocate a `RegExp` instance.
    pub(in crate::runtime) fn construct_regex(
        &mut self,
        pattern: &JsString,
        flags: &str,
    ) -> Result<ObjectId, JsError> {
        // Keep compilation errors ahead of the documented object-heap limit.
        // Unlike the compile cache, a live wrapper's own record cannot be
        // evicted. Charge its allocation through the normal collector.
        let record = self.compile_regex(pattern, flags)?;
        self.ensure_heap_capacity(1)?;
        let index = self.regexes.insert(record);
        let object = self.realm.regexp_wrapper(index);
        // The flags and source are prototype accessors, not own properties; only
        // `lastIndex` is an own property of an instance.
        self.realm
            .define_hidden_data(object, "lastIndex", JsValue::Number(0.0));
        Ok(object)
    }

    /// ECMA-262 22.2.4.1 `RegExp(pattern, flags)`. `active` is the `RegExp`
    /// constructor that runs. Called without `new`, a pattern that is a
    /// RegExp-like object whose `constructor` is `active` is returned as is.
    /// A `RegExp` takes its source and flags from its record, and any other
    /// RegExp-like object through `source` and `flags`.
    pub(in crate::runtime) fn regexp_constructor_value(
        &mut self,
        dom: &mut Dom,
        active: ObjectId,
        arguments: &[JsValue],
        called_without_new: bool,
    ) -> Result<JsValue, JsError> {
        let pattern = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let flags = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        let pattern_is_regexp = self.is_regexp(dom, &pattern)?;
        if let JsValue::Object(object) = &pattern
            && called_without_new
            && pattern_is_regexp
            && matches!(flags, JsValue::Undefined)
        {
            let constructor = self.get_member(dom, *object, "constructor")?;
            if matches!(constructor, JsValue::Object(found) if found == active) {
                return Ok(pattern);
            }
        }
        let record = match &pattern {
            JsValue::Object(object) => match self.realm.host(*object) {
                Some(ObjectHost::RegExp(index)) => Some(index),
                _ => None,
            },
            _ => None,
        };
        let (source, flag_value) = match (record, &pattern) {
            (Some(index), _) => {
                let compiled = &self.regexes[index].compiled;
                let original = JsValue::String((compiled.flags().describe()).into());
                let source = JsValue::String(compiled.source());
                let flag_value = if matches!(flags, JsValue::Undefined) {
                    original
                } else {
                    flags.clone()
                };
                (source, flag_value)
            }
            (None, JsValue::Object(object)) if pattern_is_regexp => {
                let source = self.get_member(dom, *object, "source")?;
                let flag_value = if matches!(flags, JsValue::Undefined) {
                    self.get_member(dom, *object, "flags")?
                } else {
                    flags.clone()
                };
                (source, flag_value)
            }
            _ => (pattern.clone(), flags.clone()),
        };
        // Step 7: RegExpAlloc(newTarget) reads the prototype before RegExpInitialize
        // (step 8) converts the source and flags. A call without `new` uses the
        // constructor itself as newTarget.
        let new_target = match (called_without_new, self.new_target_stack.last()) {
            (false, Some(JsValue::Object(target))) => *target,
            _ => active,
        };
        let prototype = match self.get_member(dom, new_target, "prototype")? {
            JsValue::Object(prototype) => Some(prototype),
            _ => match self.realm.get_property(active, "prototype") {
                Some(JsValue::Object(prototype)) => Some(prototype),
                _ => None,
            },
        };
        // A custom newTarget prototype getter can return a fresh object that
        // only this frame holds. The conversions and allocation may now GC.
        self.with_transient_roots(prototype.as_slice(), |runtime| {
            let source = match source {
                JsValue::Undefined => JsString::empty(),
                value => runtime.to_string_coerced(dom, &value)?,
            };
            let flags_text = match flag_value {
                JsValue::Undefined => String::new(),
                value => runtime.to_string_coerced(dom, &value)?.to_lossy(),
            };
            let object = runtime.construct_regex(&source, &flags_text)?;
            if let Some(prototype) = prototype {
                runtime.realm.set_prototype(object, Some(prototype));
            }
            // Only an instance that %RegExp% itself allocates has legacy features
            // (Annex B.2.4): a subclass's `new.target` clears the flag.
            if new_target != active
                && let Some(ObjectHost::RegExp(index)) = runtime.realm.host(object)
            {
                runtime.regexes[index].legacy = false;
            }
            Ok(JsValue::Object(object))
        })
    }

    /// `RegExp.prototype.compile(pattern, flags)` (Annex B.2.4.1): recompiles the
    /// receiver in place. A `RegExp` `pattern` supplies its own source and flags,
    /// and then `flags` must be undefined. Otherwise both are converted with
    /// `ToString`, undefined reading as the empty string. `RegExpInitialize`
    /// (22.2.3.2) then sets `lastIndex` to 0 with a throwing `Set`.
    pub(in crate::runtime) fn regexp_compile(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let index = self.regex_index(receiver)?;
        // The receiver must have been allocated by this realm and have legacy features.
        if self.realm.object_realm(receiver) != self.realm.current_realm()
            || !self.regexes[index].legacy
        {
            return Err(JsError::type_error(
                "RegExp.prototype.compile requires a RegExp created by the RegExp constructor",
            ));
        }
        let pattern = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let flags = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        let source_record = match &pattern {
            JsValue::Object(object) => match self.realm.host(*object) {
                Some(ObjectHost::RegExp(source_index)) => Some(source_index),
                _ => None,
            },
            _ => None,
        };
        let (source, flags_text) = if let Some(source_index) = source_record {
            if !matches!(flags, JsValue::Undefined) {
                return Err(JsError::type_error(
                    "flags must be undefined when the pattern is a RegExp",
                ));
            }
            let compiled = &self.regexes[source_index].compiled;
            (compiled.source(), compiled.flags().describe())
        } else {
            let source = match pattern {
                JsValue::Undefined => JsString::empty(),
                value => self.to_string_coerced(dom, &value)?,
            };
            let flags_text = match flags {
                JsValue::Undefined => String::new(),
                value => self.to_string_coerced(dom, &value)?.to_lossy(),
            };
            (source, flags_text)
        };
        let legacy = self.regexes[index].legacy;
        self.regexes[index] = RegexRecord {
            legacy,
            ..self.compile_regex(&source, &flags_text)?
        };
        let last_index = PropertyName::String("lastIndex".to_owned());
        if !self.set_property_checked(dom, receiver, &last_index, JsValue::Number(0.0))? {
            return Err(JsError::type_error(
                "cannot assign to read only property 'lastIndex'",
            ));
        }
        Ok(JsValue::Object(receiver))
    }

    /// The accessors ECMA-262 22.2.6 defines on %RegExp.prototype%. An instance
    /// reads its record. The prototype itself answers the source as `(?:)` and
    /// every flag as undefined, and `flags` reads each flag through `Get`.
    pub(in crate::runtime) fn regexp_accessor(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        accessor: RegExpAccessor,
    ) -> Result<JsValue, JsError> {
        // `flags` is generic (ECMA-262 22.2.6.4), so it reads every flag through
        // `Get` even for a real RegExp, and a patched flag getter shows in it.
        if accessor == RegExpAccessor::Flags {
            return self.regexp_flags_from_getters(dom, receiver);
        }
        if let Some(ObjectHost::RegExp(index)) = self.realm.host(receiver) {
            let flags = self.regexes[index].compiled.flags();
            let value = match accessor {
                RegExpAccessor::Source => {
                    return Ok(JsValue::String(escaped_source(
                        &self.regexes[index].compiled.source(),
                    )));
                }
                RegExpAccessor::Flags => unreachable!("handled above"),
                RegExpAccessor::Global => flags.global,
                RegExpAccessor::IgnoreCase => flags.ignore_case,
                RegExpAccessor::Multiline => flags.multiline,
                RegExpAccessor::DotAll => flags.dot_all,
                RegExpAccessor::Sticky => flags.sticky,
                // `v` reads the pattern with `u` semantics internally, but the
                // `unicode` getter reports only an explicit `u` (ECMA-262 22.2.6).
                RegExpAccessor::Unicode => flags.unicode && !flags.unicode_sets,
                RegExpAccessor::UnicodeSets => flags.unicode_sets,
                RegExpAccessor::HasIndices => flags.has_indices,
            };
            return Ok(JsValue::Boolean(value));
        }
        if receiver != self.realm.regexp_prototype() {
            return Err(JsError::type_error(
                "RegExp accessor called on an incompatible receiver",
            ));
        }
        Ok(match accessor {
            RegExpAccessor::Source => JsValue::String(("(?:)".to_owned()).into()),
            _ => JsValue::Undefined,
        })
    }

    /// ECMA-262 22.2.6.4 `RegExp.prototype.flags`: each flag's getter is read
    /// with `Get`, in the spec's order, so a subclass or a patched getter shows.
    pub(in crate::runtime) fn regexp_flags_from_getters(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let mut text = String::new();
        for (name, letter, accessor) in [
            ("hasIndices", 'd', RegExpAccessor::HasIndices),
            ("global", 'g', RegExpAccessor::Global),
            ("ignoreCase", 'i', RegExpAccessor::IgnoreCase),
            ("multiline", 'm', RegExpAccessor::Multiline),
            ("dotAll", 's', RegExpAccessor::DotAll),
            ("unicode", 'u', RegExpAccessor::Unicode),
            ("unicodeSets", 'v', RegExpAccessor::UnicodeSets),
            ("sticky", 'y', RegExpAccessor::Sticky),
        ] {
            // The built-in getter answers exactly what `Get` would, so the flag
            // is read from the record; a patched or inherited getter is called.
            let set = match self.intrinsic_flag(receiver, name, accessor) {
                Some(value) => value,
                None => self.get_member(dom, receiver, name)?.is_truthy(),
            };
            if set {
                text.push(letter);
            }
        }
        Ok(JsValue::String((text).into()))
    }

    /// The flag `accessor` reads from `receiver`'s record, when `Get(receiver,
    /// name)` would run the built-in getter (see [`Self::is_intrinsic_regexp_getter`]);
    /// `None` when the getter may be patched and must be called.
    fn intrinsic_flag(
        &self,
        receiver: ObjectId,
        name: &str,
        accessor: RegExpAccessor,
    ) -> Option<bool> {
        if !self.is_intrinsic_regexp_getter(receiver, name, accessor) {
            return None;
        }
        let index = self.realm.regexp_index_of(receiver)?;
        let flags = self.regexes[index].compiled.flags();
        Some(match accessor {
            RegExpAccessor::HasIndices => flags.has_indices,
            RegExpAccessor::Global => flags.global,
            RegExpAccessor::IgnoreCase => flags.ignore_case,
            RegExpAccessor::Multiline => flags.multiline,
            RegExpAccessor::DotAll => flags.dot_all,
            RegExpAccessor::Unicode => flags.unicode && !flags.unicode_sets,
            RegExpAccessor::UnicodeSets => flags.unicode_sets,
            RegExpAccessor::Sticky => flags.sticky,
            RegExpAccessor::Source | RegExpAccessor::Flags => return None,
        })
    }

    /// Whether `Get(receiver, name)` would run the built-in `accessor` getter:
    /// `receiver` is a `RegExp` whose prototype is the intrinsic one, and that
    /// prototype still holds the built-in getter under `name`.
    pub(in crate::runtime) fn is_intrinsic_regexp_getter(
        &self,
        receiver: ObjectId,
        name: &str,
        accessor: RegExpAccessor,
    ) -> bool {
        if self.realm.regexp_index_of(receiver).is_none()
            || self.realm.has_own_string_key(receiver, name)
        {
            return false;
        }
        let prototype = self.realm.regexp_prototype();
        if self.realm.get_prototype(receiver) != Some(prototype) {
            return false;
        }
        self.realm
            .own_getter(prototype, name)
            .is_some_and(|getter| {
                matches!(
                    self.realm.host(getter),
                    Some(ObjectHost::NativeFunction(NativeFunction::RegExpAccessor(found)))
                        if found == accessor
                )
            })
    }

    pub(in crate::runtime) fn regex_index(&self, object: ObjectId) -> Result<usize, JsError> {
        match self.realm.host(object) {
            Some(ObjectHost::RegExp(index)) => Ok(index),
            _ => Err(JsError::type_error("incompatible RegExp method receiver")),
        }
    }

    /// `RegExpBuiltinExec`'s result array for a match found in `input`, the code
    /// units of `text`. The matcher works in code units, so `index` is reported as
    /// matched: `'\u{1F600}a'.match(/a/).index` is 2.
    pub(in crate::runtime) fn regex_result(
        &mut self,
        input: &[u16],
        text: &JsString,
        found: &MatchRanges,
        has_indices: bool,
    ) -> Result<JsValue, JsError> {
        let mut values = Vec::with_capacity(found.groups.len() + 1);
        values.push(JsValue::String(utf16::JsString::from_units(
            &input[found.start..found.end],
        )));
        for group in &found.groups {
            values.push(match group {
                Some((start, end)) => {
                    JsValue::String(utf16::JsString::from_units(&input[*start..*end]))
                }
                None => JsValue::Undefined,
            });
        }
        let array = self.create_array_from_values(&values)?;
        self.realm.set_property(
            array,
            "index".to_owned(),
            JsValue::Number(found.start as f64),
        );
        self.realm
            .set_property(array, "input".to_owned(), JsValue::String(text.clone()));
        let groups = if found.names.is_empty() {
            JsValue::Undefined
        } else {
            self.named_groups_object(found, input)?
        };
        self.realm.set_property(array, "groups".to_owned(), groups);
        if has_indices {
            let indices = self.match_indices(found)?;
            self.realm
                .set_property(array, "indices".to_owned(), JsValue::Object(indices));
        }
        Ok(JsValue::Object(array))
    }

    /// The `[start, end]` pair of a span, or `undefined` for a group that did
    /// not participate.
    fn index_pair(&mut self, span: Option<(usize, usize)>) -> Result<JsValue, JsError> {
        Ok(match span {
            Some((start, end)) => JsValue::Object(self.create_array_from_values(&[
                JsValue::Number(start as f64),
                JsValue::Number(end as f64),
            ])?),
            None => JsValue::Undefined,
        })
    }

    /// The `indices` array of a `d`-flag match: a pair for the whole match and
    /// for each group, plus a `groups` object for named groups (ECMA-262
    /// `MakeMatchIndicesIndexPairArray`). A repeated name takes the group that
    /// participated, as `groups` does.
    fn match_indices(&mut self, found: &MatchRanges) -> Result<ObjectId, JsError> {
        let mut values = Vec::with_capacity(found.groups.len() + 1);
        values.push(self.index_pair(Some((found.start, found.end)))?);
        for span in &found.groups {
            values.push(self.index_pair(*span)?);
        }
        let indices = self.create_array_from_values(&values)?;
        let groups = if found.names.is_empty() {
            JsValue::Undefined
        } else {
            self.ensure_heap_capacity(1)?;
            let mut entries: Vec<(&String, Option<(usize, usize)>)> = Vec::new();
            for (name, index) in found.names.iter() {
                let span = found.groups.get(index - 1).copied().flatten();
                match entries.iter_mut().find(|(existing, _)| *existing == name) {
                    Some((_, current)) => {
                        if current.is_none() {
                            *current = span;
                        }
                    }
                    None => entries.push((name, span)),
                }
            }
            let object = self.realm.create_object(None);
            for (name, span) in entries {
                let value = self.index_pair(span)?;
                self.realm.set_property(object, name.clone(), value);
            }
            JsValue::Object(object)
        };
        self.realm
            .set_property(indices, "groups".to_owned(), groups);
        Ok(indices)
    }

    /// The `groups` object of a match: a prototype-less object mapping each
    /// group name to its capture, or `undefined` for a group that did not
    /// participate (ECMA-262 §22.2.7.2 `RegExpBuiltinExec`).
    pub(in crate::runtime) fn named_groups_object(
        &mut self,
        found: &MatchRanges,
        input: &[u16],
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let groups = self.realm.create_object(None);
        // Keys follow source order, and a name shared by several groups takes
        // the value of the one that participated (at most one can).
        let mut entries: Vec<(&String, JsValue)> = Vec::new();
        for (name, index) in found.names.iter() {
            let value = match found.groups.get(index - 1) {
                Some(Some((start, end))) => {
                    JsValue::String(utf16::JsString::from_units(&input[*start..*end]))
                }
                _ => JsValue::Undefined,
            };
            match entries.iter_mut().find(|(existing, _)| *existing == name) {
                Some((_, current)) => {
                    if matches!(current, JsValue::Undefined) {
                        *current = value;
                    }
                }
                None => entries.push((name, value)),
            }
        }
        for (name, value) in entries {
            self.realm.set_property(groups, name.clone(), value);
        }
        Ok(JsValue::Object(groups))
    }

    /// ECMA-262 22.2.6.2 `RegExp.prototype.exec`: `RegExpBuiltinExec` on the
    /// receiver, which must be a `RegExp`.
    pub(in crate::runtime) fn regexp_exec(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let argument = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let text = self.to_string_value(dom, &argument)?;
        self.regexp_builtin_exec(dom, receiver, &text)
    }

    /// ECMA-262 22.2.6.16 `RegExp.prototype.test`: `RegExpExec` on any object,
    /// so a user-defined `exec` decides the answer.
    pub(in crate::runtime) fn regexp_test(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let argument = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let text = self.to_string_value(dom, &argument)?;
        let input = text.units().to_vec();
        Ok(JsValue::Boolean(!matches!(
            self.regexp_exec_step(dom, receiver, &text, &input)?,
            crate::runtime::builtins::regexp_symbols::Exec::None
        )))
    }

    /// `RegExp.prototype.toString()` (ECMA-262 22.2.6.17): `/`, then `source` and
    /// `flags` read with `Get` and converted with `ToString`, then `/`. Any object
    /// is a valid receiver, so a RegExp-like object reads its own accessors.
    pub(in crate::runtime) fn regexp_to_string(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let source = self.get_member(dom, receiver, "source")?;
        let source = self.to_string_coerced(dom, &source)?;
        let flags = self.get_member(dom, receiver, "flags")?;
        let flags = self.to_string_coerced(dom, &flags)?;
        let slash = JsString::from("/");
        Ok(JsValue::String(
            slash.concat(&source).concat(&slash).concat(&flags),
        ))
    }

    /// `RegExp.escape(string)`: the source text that matches `string` literally.
    /// Each code point is encoded by `EncodeForRegExpEscape`: a leading ASCII
    /// letter or digit as `\xHH`, syntax characters and `/` with a backslash,
    /// the control escapes as `\t \n \v \f \r`, the other punctuators, white
    /// space and line terminators as `\xHH` or `\uHHHH`, and a lone surrogate
    /// as `\uHHHH`. Everything else stands for itself.
    pub(in crate::runtime) fn regexp_escape(arguments: &[JsValue]) -> Result<JsValue, JsError> {
        let JsValue::String(text) = arguments.first().cloned().unwrap_or(JsValue::Undefined) else {
            return Err(JsError::type_error("RegExp.escape requires a string"));
        };
        let units = text.units().to_vec();
        let mut output = String::with_capacity(text.len() * 2);
        let mut index = 0usize;
        while index < units.len() {
            let lead = units[index];
            let pair = units.get(index + 1).copied().filter(|trail| {
                (0xDC00..=0xDFFF).contains(trail) && (0xD800..=0xDBFF).contains(&lead)
            });
            let (code, length) = match pair {
                Some(trail) => (
                    0x1_0000 + ((u32::from(lead) - 0xD800) << 10) + (u32::from(trail) - 0xDC00),
                    2,
                ),
                None => (u32::from(lead), 1),
            };
            let first = output.is_empty();
            escape_regexp_code_point(code, first, &mut output);
            index += length;
        }
        Ok(JsValue::String((output).into()))
    }
}

/// `EscapeRegExpPattern` (ECMA-262 22.2.6.13.1) behind the `source` getter: the
/// empty pattern reads `(?:)`, an unescaped `/` outside a class is escaped, and
/// a line terminator is written as its escape so the source stays one line.
fn escaped_source(source: &JsString) -> JsString {
    const BACKSLASH: u16 = 0x5C;
    const SLASH: u16 = 0x2F;
    const LEFT_BRACKET: u16 = 0x5B;
    const RIGHT_BRACKET: u16 = 0x5D;
    const LF: u16 = 0x0A;
    const CR: u16 = 0x0D;
    const LINE_SEPARATOR: u16 = 0x2028;
    const PARAGRAPH_SEPARATOR: u16 = 0x2029;

    if source.is_empty() {
        return JsString::from("(?:)");
    }
    // Every rewritten unit is one code unit, so the walk is over units and a
    // lone surrogate passes through untouched.
    let mut output: Vec<u16> = Vec::with_capacity(source.len());
    let mut in_class = false;
    let mut units = source.units().iter().copied();
    while let Some(unit) = units.next() {
        match unit {
            BACKSLASH => {
                output.push(unit);
                // A backslash escapes the next unit, which is copied as written;
                // a line terminator after it is written escaped.
                if let Some(next) = units.next() {
                    match next {
                        LF => output.extend("n".encode_utf16()),
                        CR => output.extend("r".encode_utf16()),
                        LINE_SEPARATOR => output.extend("u2028".encode_utf16()),
                        PARAGRAPH_SEPARATOR => output.extend("u2029".encode_utf16()),
                        other => output.push(other),
                    }
                }
            }
            LEFT_BRACKET => {
                in_class = true;
                output.push(unit);
            }
            RIGHT_BRACKET => {
                in_class = false;
                output.push(unit);
            }
            SLASH if !in_class => output.extend("\\/".encode_utf16()),
            LF => output.extend("\\n".encode_utf16()),
            CR => output.extend("\\r".encode_utf16()),
            LINE_SEPARATOR => output.extend("\\u2028".encode_utf16()),
            PARAGRAPH_SEPARATOR => output.extend("\\u2029".encode_utf16()),
            other => output.push(other),
        }
    }
    JsString::from_unit_vec(output)
}

/// `EncodeForRegExpEscape` (RegExp.escape proposal) for one code point, appended
/// to `output`. `first` is true when nothing has been emitted yet.
fn escape_regexp_code_point(code: u32, first: bool, output: &mut String) {
    let Some(character) = char::from_u32(code) else {
        // A lone surrogate is a code point `char` cannot hold.
        let _ = write!(output, "\\u{code:04x}");
        return;
    };
    if first && character.is_ascii_alphanumeric() {
        let _ = write!(output, "\\x{code:02x}");
        return;
    }
    match character {
        '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        | '/' => {
            output.push('\\');
            output.push(character);
        }
        '\t' => output.push_str("\\t"),
        '\n' => output.push_str("\\n"),
        '\u{b}' => output.push_str("\\v"),
        '\u{c}' => output.push_str("\\f"),
        '\r' => output.push_str("\\r"),
        ',' | '-' | '=' | '<' | '>' | '#' | '&' | '!' | '%' | ':' | ';' | '@' | '~' | '\''
        | '`' | '"' => {
            let _ = write!(output, "\\x{code:02x}");
        }
        _ if is_regexp_escape_space(code) => {
            if code <= 0xFF {
                let _ = write!(output, "\\x{code:02x}");
            } else {
                let _ = write!(output, "\\u{code:04x}");
            }
        }
        _ => output.push(character),
    }
}

/// `WhiteSpace` and `LineTerminator` (ECMA-262 12.2-12.3) as `RegExp.escape`
/// names them: the Zs category plus tab, vertical tab, form feed, no-break
/// space, the byte-order mark and the line terminators.
fn is_regexp_escape_space(code: u32) -> bool {
    matches!(
        code,
        0x09..=0x0D
            | 0x20
            | 0xA0
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
            | 0xFEFF
    )
}

/// The legacy `RegExp` statics (ECMA-262 Annex B.2.5) of the last successful
/// built-in match. A failed match leaves them untouched.
#[derive(Debug, Default)]
pub(in crate::runtime) struct LegacyRegExpState {
    input: Vec<u16>,
    matched: Vec<u16>,
    left: Vec<u16>,
    right: Vec<u16>,
    /// Groups 1..=9 of the last match, `None` for a group that did not
    /// participate.
    captures: Vec<Option<Vec<u16>>>,
    last_paren: Option<Vec<u16>>,
}

impl LegacyRegExpState {
    fn record(&mut self, input: &[u16], found: &crate::regex::MatchRanges) {
        let mut captures: Vec<Option<Vec<u16>>> = found
            .groups
            .iter()
            .map(|group| group.map(|(start, end)| input[start..end].to_vec()))
            .collect();
        let last_paren = captures.iter().rev().find_map(Clone::clone);
        captures.truncate(9);
        *self = Self {
            input: input.to_vec(),
            matched: input[found.start..found.end].to_vec(),
            left: input[..found.start].to_vec(),
            right: input[found.end..].to_vec(),
            captures,
            last_paren,
        };
    }
}

fn static_string(units: Vec<u16>) -> JsValue {
    JsValue::String(JsString::from_unit_vec(units))
}

impl JsRuntime {
    /// Annex B.2.5: every successful built-in match updates the legacy statics.
    pub(in crate::runtime) fn record_legacy_regexp_match(
        &mut self,
        input: &[u16],
        found: &crate::regex::MatchRanges,
    ) {
        self.legacy_regexp[self.realm.current_realm().0].record(input, found);
    }

    /// The legacy accessor belongs to the intrinsic constructor of its own realm.
    /// A replaced global, subclass, foreign intrinsic or arbitrary object is not that constructor.
    fn require_regexp_static_receiver(&self, receiver: ObjectId) -> Result<(), JsError> {
        if receiver == self.realm.regexp_constructor() {
            Ok(())
        } else {
            Err(JsError::type_error(
                "RegExp legacy accessor requires its intrinsic constructor",
            ))
        }
    }

    /// One legacy static read. `$1`..`$9` are `undefined` when the group did
    /// not participate in the last match.
    fn regexp_static(&self, property: RegExpStaticProperty) -> JsValue {
        let state = &self.legacy_regexp[self.realm.current_realm().0];
        match property {
            RegExpStaticProperty::Input => static_string(state.input.clone()),
            RegExpStaticProperty::LastMatch => static_string(state.matched.clone()),
            RegExpStaticProperty::LastParen => state
                .last_paren
                .clone()
                .map_or(JsValue::Undefined, static_string),
            RegExpStaticProperty::LeftContext => static_string(state.left.clone()),
            RegExpStaticProperty::RightContext => static_string(state.right.clone()),
            RegExpStaticProperty::Capture(index) => state
                .captures
                .get(usize::from(index).saturating_sub(1))
                .cloned()
                .flatten()
                .map_or(JsValue::Undefined, static_string),
        }
    }

    /// `RegExp.input` and `RegExp.$_` have setters; the other legacy statics do
    /// not, so this only ever runs for `Input`.
    fn regexp_static_setter(
        &mut self,
        dom: &mut Dom,
        property: RegExpStaticProperty,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if property == RegExpStaticProperty::Input {
            let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
            let text = self.to_string_value(dom, &value)?;
            self.legacy_regexp[self.realm.current_realm().0].input = text.units().to_vec();
        }
        Ok(JsValue::Undefined)
    }
}
