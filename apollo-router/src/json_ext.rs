//! Performance oriented JSON manipulation.

#![allow(missing_docs)] // FIXME

use std::fmt;

use num_traits::ToPrimitive;
use once_cell::sync::Lazy;
use regex::Captures;
use regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use serde_json_bytes::ByteString;
use serde_json_bytes::Entry;
use serde_json_bytes::Map;
pub(crate) use serde_json_bytes::Value;

use crate::error::FetchError;
use crate::spec::Schema;
use crate::spec::TYPENAME;

/// A JSON object.
pub(crate) type Object = Map<ByteString, Value>;

const FRAGMENT_PREFIX: &str = "... on ";

static TYPE_CONDITIONS_REGEX: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\|\[(?<condition>.+?)?\]")
        .expect("this regex to check for type conditions is valid")
});

/// Extract the condition list from the regex captures.
fn extract_matched_conditions(caps: &Captures) -> TypeConditions {
    caps.name("condition")
        .map(|c| c.as_str().split(',').map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

fn split_path_element_and_type_conditions(s: &str) -> (String, Option<TypeConditions>) {
    let mut type_conditions = None;
    let path_element = TYPE_CONDITIONS_REGEX.replace(s, |caps: &Captures| {
        type_conditions = Some(extract_matched_conditions(caps));
        ""
    });
    (path_element.to_string(), type_conditions)
}

macro_rules! extract_key_value_from_object {
    ($object:expr, $key:literal, $pattern:pat => $var:ident) => {{
        match $object.remove($key) {
            Some($pattern) => Ok(Some($var)),
            None | Some(crate::json_ext::Value::Null) => Ok(None),
            _ => Err(concat!("invalid type for key: ", $key)),
        }
    }};
    ($object:expr, $key:literal) => {{
        match $object.remove($key) {
            None | Some(crate::json_ext::Value::Null) => None,
            Some(value) => Some(value),
        }
    }};
}

macro_rules! ensure_array {
    ($value:expr) => {{
        match $value {
            crate::json_ext::Value::Array(a) => Ok(a),
            _ => Err("invalid type, expected an array"),
        }
    }};
}

macro_rules! ensure_object {
    ($value:expr) => {{
        match $value {
            crate::json_ext::Value::Object(o) => Ok(o),
            _ => Err("invalid type, expected an object"),
        }
    }};
}

#[doc(hidden)]
/// Extension trait for [`serde_json::Value`].
pub(crate) trait ValueExt {
    /// Deep merge the JSON objects, array and override the values in `&mut self` if they already
    /// exists.
    #[track_caller]
    fn deep_merge(&mut self, other: Self);

    /// Deep merge two JSON objects, overwriting values in `self` if it has the same key as `other`.
    /// For GraphQL response objects, this uses schema information to avoid overwriting a concrete
    /// `__typename` with an interface name.
    #[track_caller]
    fn type_aware_deep_merge(&mut self, other: Self, schema: &Schema);

    /// Returns `true` if the values are equal and the objects are ordered the same.
    ///
    /// **Note:** this is recursive.
    #[cfg(test)]
    fn eq_and_ordered(&self, other: &Self) -> bool;

    /// Returns `true` if the set is a subset of another, i.e., `other` contains at least all the
    /// values in `self`.
    #[track_caller]
    #[cfg(test)]
    fn is_subset(&self, superset: &Value) -> bool;

    /// Create a `Value` by inserting a value at a subpath.
    ///
    /// This will create objects, arrays and null nodes as needed if they
    /// are not present: the resulting Value is meant to be merged with an
    /// existing one that contains those nodes.
    #[track_caller]
    fn from_path(path: &Path, value: Value) -> Value;

    /// Insert a `Value` at a `Path`
    #[allow(dead_code)]
    #[track_caller]
    fn insert(&mut self, path: &Path, value: Value) -> Result<(), FetchError>;

    /// Get a `Value` from a `Path`
    #[track_caller]
    fn get_path<'a>(&'a self, schema: &Schema, path: &'a Path) -> Result<&'a Value, FetchError>;

    /// Select all values matching a `Path`.
    ///
    /// the function passed as argument will be called with the values found and their Path
    /// if it encounters an invalid value, it will ignore it and continue
    #[track_caller]
    fn select_values_and_paths<'a, F>(&'a self, schema: &Schema, path: &'a Path, f: F)
    where
        F: FnMut(&Path, &'a Value);

    /// Select all values matching a `Path`, and allows to mutate those values.
    ///
    /// The behavior of the method is otherwise the same as it's non-mutable counterpart
    #[track_caller]
    fn select_values_and_paths_mut<'a, F>(&'a mut self, schema: &Schema, path: &'a Path, f: F)
    where
        F: FnMut(&Path, &'a mut Value);

    #[track_caller]
    fn is_valid_float_input(&self) -> bool;

    #[track_caller]
    fn is_valid_int_input(&self) -> bool;

    #[track_caller]
    fn is_valid_id_input(&self) -> bool;

    /// Returns whether this value is an object that matches the provided type.
    ///
    /// More precisely, this checks that this value is an object, looks at
    /// its `__typename` field and checks if that  `__typename` is either
    /// `maybe_type` or a subtype of it.
    ///
    /// If the value is not an object, this will always return `false`, but
    /// if the value is an object with no `__typename` field, then we default
    /// to `true` (meaning that the absences of way to check, we assume the
    /// value is of your expected type).
    ///
    /// TODO: in theory, this later default behaviour shouldn't matter since
    /// we should avoid calling this in cases where the `__typename` is
    /// unknown, but it is currently *relied* on due to some not-quite-right
    /// behaviour. See the comment in `ExecutionService.call` around the call
    /// to `select_values_and_paths` for details (the later relies on this
    /// function to handle `PathElement::Fragment`).
    #[track_caller]
    fn is_object_of_type(&self, schema: &Schema, maybe_type: &str) -> bool;

    fn as_i32(&self) -> Option<i32>;
}

impl ValueExt for Value {
    fn deep_merge(&mut self, other: Self) {
        match (self, other) {
            (Value::Object(a), Value::Object(b)) => {
                if a.is_empty() {
                    *a = b;
                    return;
                }
                for (key, value) in b.into_iter() {
                    match a.entry(key) {
                        Entry::Vacant(e) => {
                            e.insert(value);
                        }
                        Entry::Occupied(e) => {
                            e.into_mut().deep_merge(value);
                        }
                    }
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                if a.is_empty() {
                    *a = b;
                    return;
                }
                let mut b_iter = b.into_iter();
                for a_value in a.iter_mut() {
                    let Some(b_value) = b_iter.next() else {
                        break;
                    };
                    a_value.deep_merge(b_value);
                }
                a.extend(b_iter);
            }
            (_, Value::Null) => {}
            (Value::Object(_), Value::Array(_)) => {
                failfast_debug!("trying to replace an object with an array");
            }
            (Value::Array(_), Value::Object(_)) => {
                failfast_debug!("trying to replace an array with an object");
            }
            (a, b) => {
                if b != Value::Null {
                    *a = b;
                }
            }
        }
    }

    fn type_aware_deep_merge(&mut self, other: Self, schema: &Schema) {
        match (self, other) {
            (Value::Object(a), Value::Object(b)) => {
                if a.is_empty() {
                    *a = b;
                    return;
                }
                for (key, value) in b.into_iter() {
                    let is_typename = key.as_str() == TYPENAME;
                    match a.entry(key) {
                        Entry::Vacant(e) => {
                            e.insert(value);
                        }
                        Entry::Occupied(e) => match (e.into_mut(), value) {
                            (Value::String(type1), Value::String(type2)) if is_typename => {
                                // If type1 is a subtype of type2, we skip this overwrite to preserve the more specific `__typename`
                                // in the response. Ideally, we could use `Schema::is_implementation`, but that looks to be buggy
                                // and does not catch the problem we are trying to resolve.
                                if !schema.is_subtype(type2.as_str(), type1.as_str()) {
                                    *type1 = type2;
                                }
                            }
                            (t, s) => t.type_aware_deep_merge(s, schema),
                        },
                    }
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                if a.is_empty() {
                    *a = b;
                    return;
                }
                let mut b_iter = b.into_iter();
                for a_value in a.iter_mut() {
                    let Some(b_value) = b_iter.next() else {
                        break;
                    };
                    a_value.type_aware_deep_merge(b_value, schema);
                }
                a.extend(b_iter);
            }
            (_, Value::Null) => {}
            (Value::Object(_), Value::Array(_)) => {
                failfast_debug!("trying to replace an object with an array");
            }
            (Value::Array(_), Value::Object(_)) => {
                failfast_debug!("trying to replace an array with an object");
            }
            (a, b) => {
                if b != Value::Null {
                    *a = b;
                }
            }
        }
    }

    #[cfg(test)]
    fn eq_and_ordered(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Object(a), Value::Object(b)) => {
                let mut it_a = a.iter();
                let mut it_b = b.iter();

                loop {
                    match (it_a.next(), it_b.next()) {
                        (Some(_), None) | (None, Some(_)) => break false,
                        (None, None) => break true,
                        (Some((field_a, value_a)), Some((field_b, value_b)))
                            if field_a == field_b && ValueExt::eq_and_ordered(value_a, value_b) =>
                        {
                            continue;
                        }
                        (Some(_), Some(_)) => break false,
                    }
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                let mut it_a = a.iter();
                let mut it_b = b.iter();

                loop {
                    match (it_a.next(), it_b.next()) {
                        (Some(_), None) | (None, Some(_)) => break false,
                        (None, None) => break true,
                        (Some(value_a), Some(value_b))
                            if ValueExt::eq_and_ordered(value_a, value_b) =>
                        {
                            continue;
                        }
                        (Some(_), Some(_)) => break false,
                    }
                }
            }
            (a, b) => a == b,
        }
    }

    #[cfg(test)]
    fn is_subset(&self, superset: &Value) -> bool {
        match (self, superset) {
            (Value::Object(subset), Value::Object(superset)) => {
                subset.iter().all(|(key, value)| {
                    if let Some(other) = superset.get(key) {
                        value.is_subset(other)
                    } else {
                        false
                    }
                })
            }
            (Value::Array(subset), Value::Array(superset)) => {
                subset.len() == superset.len()
                    && subset.iter().enumerate().all(|(index, value)| {
                        if let Some(other) = superset.get(index) {
                            value.is_subset(other)
                        } else {
                            false
                        }
                    })
            }
            (a, b) => a == b,
        }
    }

    #[track_caller]
    fn from_path(path: &Path, value: Value) -> Value {
        let mut res_value = Value::default();
        let mut current_node = &mut res_value;

        for p in path.iter() {
            match p {
                // Type conditions don't matter here since we're just creating a default value.
                PathElement::Flatten(_) => {
                    return res_value;
                }

                &PathElement::Index(index) => match current_node {
                    Value::Array(a) => {
                        for _ in 0..index {
                            a.push(Value::default());
                        }
                        a.push(Value::default());
                        current_node = a
                            .get_mut(index)
                            .expect("we just created the value at that index");
                    }
                    Value::Null => {
                        let mut a = Vec::new();
                        for _ in 0..index {
                            a.push(Value::default());
                        }
                        a.push(Value::default());

                        *current_node = Value::Array(a);
                        current_node = current_node
                            .as_array_mut()
                            .expect("current_node was just set to a Value::Array")
                            .get_mut(index)
                            .expect("we just created the value at that index");
                    }
                    other => unreachable!("unreachable node: {:?}", other),
                },
                // Type conditions don't matter here since we're just creating a default value.
                PathElement::Key(k, _) => {
                    let mut m = Map::new();
                    m.insert(k.as_str(), Value::default());

                    *current_node = Value::Object(m);
                    current_node = current_node
                        .as_object_mut()
                        .expect("current_node was just set to a Value::Object")
                        .get_mut(k.as_str())
                        .expect("the value at that key was just inserted");
                }
                PathElement::Fragment(_) => {}
            }
        }

        *current_node = value;
        res_value
    }

    /// Insert a `Value` at a `Path`
    #[track_caller]
    fn insert(&mut self, path: &Path, mut value: Value) -> Result<(), FetchError> {
        let mut current_node = self;

        for p in path.iter() {
            match p {
                PathElement::Flatten(type_conditions) => {
                    value = filter_type_conditions(value, type_conditions);
                    if current_node.is_null() {
                        let a = Vec::new();
                        *current_node = Value::Array(a);
                    } else if !current_node.is_array() {
                        return Err(FetchError::ExecutionPathNotFound {
                            reason: "expected an array".to_string(),
                        });
                    }
                }

                &PathElement::Index(index) => match current_node {
                    Value::Array(a) => {
                        // add more elements if the index is after the end
                        if a.len() <= index {
                            a.resize(index + 1, Value::Null);
                        }
                        current_node = a
                            .get_mut(index)
                            .expect("we just created the value at that index");
                    }
                    Value::Null => {
                        *current_node = Value::Array(vec![Value::Null; index + 1]);
                        current_node = current_node
                            .as_array_mut()
                            .expect("current_node was just set to a Value::Array")
                            .get_mut(index)
                            .expect("we just created the value at that index");
                    }
                    _other => {
                        return Err(FetchError::ExecutionPathNotFound {
                            reason: "expected an array".to_string(),
                        });
                    }
                },
                PathElement::Key(k, type_conditions) => {
                    value = filter_type_conditions(value, type_conditions);
                    match current_node {
                        Value::Object(o) => {
                            current_node = o
                                .get_mut(k.as_str())
                                .expect("the value at that key was just inserted");
                        }
                        Value::Null => {
                            let mut m = Map::with_capacity(1);
                            m.insert(k.as_str(), Value::default());

                            *current_node = Value::Object(m);
                            current_node = current_node
                                .as_object_mut()
                                .expect("current_node was just set to a Value::Object")
                                .values_mut()
                                .next()
                                .expect("the value at that key was just inserted");
                        }
                        _other => {
                            return Err(FetchError::ExecutionPathNotFound {
                                reason: "expected an object".to_string(),
                            });
                        }
                    }
                }
                PathElement::Fragment(_) => {}
            }
        }

        *current_node = value;
        Ok(())
    }

    /// Get a `Value` from a `Path`
    #[track_caller]
    fn get_path<'a>(&'a self, schema: &Schema, path: &'a Path) -> Result<&'a Value, FetchError> {
        let mut res = Err(FetchError::ExecutionPathNotFound {
            reason: "value not found".to_string(),
        });
        iterate_path(
            schema,
            &mut Path::default(),
            &path.0,
            self,
            &mut |_path, value| {
                res = Ok(value);
            },
        );
        res
    }

    #[track_caller]
    fn select_values_and_paths<'a, F>(&'a self, schema: &Schema, path: &'a Path, mut f: F)
    where
        F: FnMut(&Path, &'a Value),
    {
        iterate_path(schema, &mut Path::default(), &path.0, self, &mut f)
    }

    #[track_caller]
    fn select_values_and_paths_mut<'a, F>(&'a mut self, schema: &Schema, path: &'a Path, mut f: F)
    where
        F: FnMut(&Path, &'a mut Value),
    {
        iterate_path_mut(schema, &mut Path::default(), &path.0, self, &mut f)
    }

    #[track_caller]
    fn is_valid_id_input(&self) -> bool {
        // https://spec.graphql.org/October2021/#sec-ID.Input-Coercion
        match self {
            // Any string and integer values are accepted
            Value::String(_) => true,
            Value::Number(n) => n.is_i64() || n.is_u64(),
            _ => false,
        }
    }

    #[track_caller]
    fn is_valid_float_input(&self) -> bool {
        // https://spec.graphql.org/draft/#sec-Float.Input-Coercion
        match self {
            // When expected as an input type, both integer and float input values are accepted.
            Value::Number(n) if n.is_f64() => true,
            // Integer input values are coerced to Float by adding an empty fractional part, for example 1.0 for the integer input value 1.
            Value::Number(n) => n.is_i64(),
            // All other input values, including strings with numeric content, must raise a request error indicating an incorrect type.
            _ => false,
        }
    }

    #[track_caller]
    fn is_valid_int_input(&self) -> bool {
        // https://spec.graphql.org/June2018/#sec-Int
        // The Int scalar type represents a signed 32‐bit numeric non‐fractional value.
        // When expected as an input type, only integer input values are accepted.
        // All other input values, including strings with numeric content, must raise a query error indicating an incorrect type.
        self.as_i64().and_then(|x| i32::try_from(x).ok()).is_some()
            || self.as_u64().and_then(|x| i32::try_from(x).ok()).is_some()
    }

    #[track_caller]
    fn is_object_of_type(&self, schema: &Schema, maybe_type: &str) -> bool {
        self.is_object()
            && self
                .get(TYPENAME)
                .and_then(|v| v.as_str())
                .is_none_or(|typename| {
                    typename == maybe_type || schema.is_subtype(maybe_type, typename)
                })
    }

    fn as_i32(&self) -> Option<i32> {
        self.as_i64()?.to_i32()
    }
}

#[allow(dead_code)]
fn filter_type_conditions(value: Value, type_conditions: &Option<TypeConditions>) -> Value {
    if let Some(tc) = type_conditions {
        match value {
            Value::Object(ref o) => {
                if let Some(Value::String(type_name)) = &o.get("__typename")
                    && !tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                {
                    return Value::Null;
                }
            }
            Value::Array(v) => {
                return Value::Array(
                    v.into_iter()
                        .map(|v| filter_type_conditions(v, type_conditions))
                        .collect(),
                );
            }
            _ => {}
        }
    }
    value
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompactPathElement {
    Key(u32),
    Index(usize),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct InvertedPaths {
    pub(crate) keys: Vec<ByteString>,
    pub(crate) paths: Vec<Vec<Vec<CompactPathElement>>>,
}

impl InvertedPaths {
    pub(crate) fn keys(&self) -> &[ByteString] {
        &self.keys
    }

    pub(crate) fn get(&self, index: usize) -> Option<&[Vec<CompactPathElement>]> {
        self.paths.get(index).map(Vec::as_slice)
    }

    pub(crate) fn to_path(&self, compact: &[CompactPathElement]) -> Path {
        Path(
            compact
                .iter()
                .map(|elem| match *elem {
                    CompactPathElement::Key(idx) => {
                        PathElement::Key(self.keys[idx as usize].as_str().to_string(), None)
                    }
                    CompactPathElement::Index(i) => PathElement::Index(i),
                })
                .collect(),
        )
    }

    pub(crate) fn iter_paths(&self) -> impl Iterator<Item = Path> + '_ {
        self.paths
            .iter()
            .flat_map(|group| group.iter().map(|compact| self.to_path(compact)))
    }

    #[cfg(test)]
    pub(crate) fn to_paths(&self) -> Vec<Vec<Path>> {
        self.paths
            .iter()
            .map(|group| group.iter().map(|c| self.to_path(c)).collect())
            .collect()
    }
}

impl From<Vec<Vec<Path>>> for InvertedPaths {
    fn from(groups: Vec<Vec<Path>>) -> Self {
        let mut keys: Vec<ByteString> = Vec::new();
        let mut intern = |s: &str| -> u32 {
            if let Some(pos) = keys.iter().position(|k| k.as_str() == s) {
                pos as u32
            } else {
                let idx = keys.len() as u32;
                keys.push(ByteString::from(s));
                idx
            }
        };
        let paths = groups
            .into_iter()
            .map(|group| {
                group
                    .into_iter()
                    .map(|p| {
                        p.0.into_iter()
                            .filter_map(|elem| match elem {
                                PathElement::Key(k, _) => Some(CompactPathElement::Key(intern(&k))),
                                PathElement::Index(i) => Some(CompactPathElement::Index(i)),
                                PathElement::Flatten(_) | PathElement::Fragment(_) => None,
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect();
        Self { keys, paths }
    }
}

pub(crate) fn insert_compact_path(
    root: &mut Value,
    keys: &[ByteString],
    path: &[CompactPathElement],
    value: Value,
) -> Result<(), FetchError> {
    let mut current_node = root;

    for &elem in path {
        match elem {
            CompactPathElement::Index(index) => match current_node {
                Value::Array(a) => {
                    if a.len() <= index {
                        a.resize(index + 1, Value::Null);
                    }
                    current_node = a
                        .get_mut(index)
                        .expect("we just created the value at that index");
                }
                Value::Null => {
                    *current_node = Value::Array(vec![Value::Null; index + 1]);
                    current_node = current_node
                        .as_array_mut()
                        .expect("current_node was just set to a Value::Array")
                        .get_mut(index)
                        .expect("we just created the value at that index");
                }
                _ => {
                    return Err(FetchError::ExecutionPathNotFound {
                        reason: "expected an array".to_string(),
                    });
                }
            },
            CompactPathElement::Key(k_idx) => {
                let key = &keys[k_idx as usize];
                match current_node {
                    Value::Object(o) => {
                        current_node = o
                            .get_mut(key.as_str())
                            .expect("the value at that key was just inserted");
                    }
                    Value::Null => {
                        let mut m = Map::with_capacity(1);
                        m.insert(key.clone(), Value::Null);

                        *current_node = Value::Object(m);
                        current_node = current_node
                            .as_object_mut()
                            .expect("current_node was just set to a Value::Object")
                            .values_mut()
                            .next()
                            .expect("the value at that key was just inserted");
                    }
                    _ => {
                        return Err(FetchError::ExecutionPathNotFound {
                            reason: "expected an object".to_string(),
                        });
                    }
                }
            }
        }
    }

    *current_node = value;
    Ok(())
}

static NULL_VALUE: Value = Value::Null;

/// Stack-allocated slice of immutable JSON layers (oldest/base first, newest/top last),
/// representing the logical result of `type_aware_deep_merge` without cloning.
pub(crate) enum ValueLayers<'a> {
    Inline {
        buf: [&'a Value; 8],
        len: usize,
    },
    Heap(Vec<&'a Value>),
}

impl<'a> ValueLayers<'a> {
    #[inline]
    pub(crate) fn new() -> Self {
        Self::Inline {
            buf: [&NULL_VALUE; 8],
            len: 0,
        }
    }

    #[inline]
    pub(crate) fn from_slice(layers: &[&'a Value]) -> Self {
        if layers.len() <= 8 {
            let mut buf = [&NULL_VALUE; 8];
            buf[..layers.len()].copy_from_slice(layers);
            Self::Inline {
                buf,
                len: layers.len(),
            }
        } else {
            Self::Heap(layers.to_vec())
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, value: &'a Value) {
        match self {
            Self::Inline { buf, len } => {
                if *len < buf.len() {
                    buf[*len] = value;
                    *len += 1;
                } else {
                    let mut v = Vec::with_capacity(16);
                    v.extend_from_slice(buf);
                    v.push(value);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.push(value),
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        match self {
            Self::Inline { len, .. } => *len = 0,
            Self::Heap(v) => v.clear(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len,
            Self::Heap(v) => v.len(),
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[&'a Value] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

/// Push `v` into `out` following `type_aware_deep_merge` semantics:
/// - `Null` does not overwrite a non-null value.
/// - `Object` merges with `Object`, `Array` merges with `Array`.
/// - Mismatched `Object`/`Array` keeps the existing container (matching `type_aware_deep_merge`).
/// - Non-null scalar replaces any previous value.
#[inline]
fn push_merged_layer<'a>(out: &mut ValueLayers<'a>, v: &'a Value) {
    if v.is_null() {
        if out.is_empty() {
            out.push(v);
        }
        return;
    }
    let slice = out.as_slice();
    if let Some(first) = slice.first() {
        match (first, v) {
            (Value::Object(_), Value::Object(_)) | (Value::Array(_), Value::Array(_)) => {
                out.push(v);
            }
            (Value::Object(_), Value::Array(_)) | (Value::Array(_), Value::Object(_)) => {
                // `type_aware_deep_merge` ignores Object<-Array and Array<-Object
            }
            _ => {
                out.clear();
                out.push(v);
            }
        }
    } else {
        out.push(v);
    }
}

pub(crate) fn resolve_layered_typename<'a>(
    layers: &[&'a Value],
    schema: &Schema,
) -> Option<&'a str> {
    let mut resolved: Option<&'a str> = None;
    for layer in layers {
        if let Some(t) = layer
            .as_object()
            .and_then(|o| o.get(TYPENAME))
            .and_then(|v| v.as_str())
        {
            match resolved {
                None => resolved = Some(t),
                Some(prev) => {
                    if !schema.is_subtype(t, prev) {
                        resolved = Some(t);
                    }
                }
            }
        }
    }
    resolved
}

pub(crate) fn resolve_layered_key<'a>(layers: &[&'a Value], key: &str) -> ValueLayers<'a> {
    let mut out = ValueLayers::new();
    for layer in layers {
        if let Value::Object(o) = layer
            && let Some(v) = o.get(key)
        {
            push_merged_layer(&mut out, v);
        }
    }
    out
}

pub(crate) fn resolve_layered_key_value<'a>(
    layers: &[&'a Value],
    key: &str,
) -> Option<(&'a ByteString, ValueLayers<'a>)> {
    let mut found_key: Option<&'a ByteString> = None;
    let mut out = ValueLayers::new();
    for layer in layers {
        if let Value::Object(o) = layer
            && let Some((k, v)) = o.get_key_value(key)
        {
            if found_key.is_none() {
                found_key = Some(k);
            }
            push_merged_layer(&mut out, v);
        }
    }
    found_key.map(|k| (k, out))
}

pub(crate) fn resolve_layered_index<'a>(layers: &[&'a Value], index: usize) -> ValueLayers<'a> {
    let mut out = ValueLayers::new();
    for layer in layers {
        if let Value::Array(a) = layer
            && let Some(v) = a.get(index)
        {
            push_merged_layer(&mut out, v);
        }
    }
    out
}

pub(crate) fn layered_array_len(layers: &[&Value]) -> Option<usize> {
    let mut max_len: Option<usize> = None;
    for layer in layers {
        if let Value::Array(a) = layer {
            max_len = Some(max_len.map_or(a.len(), |m| m.max(a.len())));
        }
    }
    max_len
}

pub(crate) fn layered_is_object(layers: &[&Value]) -> bool {
    layers.iter().any(|l| l.is_object())
}

pub(crate) fn layered_is_object_of_type(
    layers: &[&Value],
    schema: &Schema,
    maybe_type: &str,
) -> bool {
    if !layered_is_object(layers) {
        return false;
    }
    resolve_layered_typename(layers, schema).is_none_or(|typename| {
        typename == maybe_type || schema.is_subtype(maybe_type, typename)
    })
}

pub(crate) fn materialize_layers(layers: &[&Value], schema: &Schema) -> Value {
    let mut iter = layers.iter();
    let Some(first) = iter.next() else {
        return Value::Null;
    };
    let mut merged = (*first).clone();
    for layer in iter {
        merged.type_aware_deep_merge((*layer).clone(), schema);
    }
    merged
}

pub(crate) fn is_path_null_or_missing_layered(
    layers: &[&Value],
    schema: &Schema,
    path: &Path,
) -> bool {
    if layers.len() == 1 {
        return layers[0]
            .get_path(schema, path)
            .map(|value| value.is_null())
            .unwrap_or(true);
    }
    let mut is_null_or_missing = true;
    let mut keys = Vec::new();
    select_values_and_compact_paths_layered(layers, schema, path, &mut keys, |_p, leaf| {
        is_null_or_missing = leaf.iter().all(|v| v.is_null());
    });
    is_null_or_missing
}

pub(crate) fn select_values_and_compact_paths_layered<'a, F>(
    layers: &[&'a Value],
    schema: &Schema,
    path: &'a Path,
    keys: &mut Vec<ByteString>,
    mut f: F,
) where
    F: FnMut(&[CompactPathElement], &[&'a Value]),
{
    if layers.len() == 1 {
        select_values_and_compact_paths(layers[0], schema, path, keys, |p, v| f(p, &[v]));
        return;
    }

    let mut key_indices = Vec::with_capacity(path.0.len());
    for elem in &path.0 {
        if let PathElement::Key(k, _) = elem {
            let idx = if let Some(pos) =
                keys.iter().position(|existing| existing.as_str() == k.as_str())
            {
                pos as u32
            } else {
                let idx = keys.len() as u32;
                keys.push(ByteString::from(k.as_str()));
                idx
            };
            key_indices.push(idx);
        } else {
            key_indices.push(u32::MAX);
        }
    }

    let mut parent = Vec::with_capacity(path.0.len());
    iterate_path_compact_layered(schema, &mut parent, &path.0, &key_indices, layers, &mut f);
}

fn iterate_path_compact_layered<'a, F>(
    schema: &Schema,
    parent: &mut Vec<CompactPathElement>,
    path: &'a [PathElement],
    key_indices: &[u32],
    layers: &[&'a Value],
    f: &mut F,
) where
    F: FnMut(&[CompactPathElement], &[&'a Value]),
{
    if layers.is_empty() {
        return;
    }
    if layers.len() == 1 {
        iterate_path_compact(schema, parent, path, key_indices, layers[0], &mut |p, v| {
            f(p, &[v])
        });
        return;
    }

    match path.first() {
        None => f(parent, layers),
        Some(PathElement::Flatten(type_conditions)) => {
            if let Some(len) = layered_array_len(layers) {
                for i in 0..len {
                    let elem = resolve_layered_index(layers, i);
                    let elem_slice = elem.as_slice();
                    if let Some(tc) = type_conditions {
                        if !tc.is_empty() {
                            if layered_is_object(elem_slice)
                                && let Some(type_name) =
                                    resolve_layered_typename(elem_slice, schema)
                                && tc.iter().any(|tc| tc.as_str() == type_name)
                            {
                                parent.push(CompactPathElement::Index(i));
                                iterate_path_compact_layered(
                                    schema,
                                    parent,
                                    &path[1..],
                                    &key_indices[1..],
                                    elem_slice,
                                    f,
                                );
                                parent.pop();
                            }

                            if let Some(inner_len) = layered_array_len(elem_slice) {
                                for j in 0..inner_len {
                                    let inner = resolve_layered_index(elem_slice, j);
                                    let inner_slice = inner.as_slice();
                                    if layered_is_object(inner_slice)
                                        && let Some(type_name) =
                                            resolve_layered_typename(inner_slice, schema)
                                        && tc.iter().any(|tc| tc.as_str() == type_name)
                                    {
                                        parent.push(CompactPathElement::Index(j));
                                        iterate_path_compact_layered(
                                            schema,
                                            parent,
                                            &path[1..],
                                            &key_indices[1..],
                                            inner_slice,
                                            f,
                                        );
                                        parent.pop();
                                    }
                                }
                            }
                        }
                    } else {
                        parent.push(CompactPathElement::Index(i));
                        iterate_path_compact_layered(
                            schema,
                            parent,
                            &path[1..],
                            &key_indices[1..],
                            elem_slice,
                            f,
                        );
                        parent.pop();
                    }
                }
            }
        }
        Some(PathElement::Index(i)) => {
            let elem = resolve_layered_index(layers, *i);
            if !elem.is_empty() {
                parent.push(CompactPathElement::Index(*i));
                iterate_path_compact_layered(
                    schema,
                    parent,
                    &path[1..],
                    &key_indices[1..],
                    elem.as_slice(),
                    f,
                );
                parent.pop();
            }
        }
        Some(PathElement::Key(k, type_conditions)) => {
            let k_idx = key_indices[0];
            if let Some(tc) = type_conditions {
                if !tc.is_empty() {
                    if layered_is_object(layers) {
                        let child = resolve_layered_key(layers, k.as_str());
                        let child_slice = child.as_slice();
                        if !child_slice.is_empty()
                            && let Some(type_name) = resolve_layered_typename(child_slice, schema)
                            && tc.iter().any(|tc| tc.as_str() == type_name)
                        {
                            parent.push(CompactPathElement::Key(k_idx));
                            iterate_path_compact_layered(
                                schema,
                                parent,
                                &path[1..],
                                &key_indices[1..],
                                child_slice,
                                f,
                            );
                            parent.pop();
                        }
                    } else if let Some(len) = layered_array_len(layers) {
                        for i in 0..len {
                            let elem = resolve_layered_index(layers, i);
                            let elem_slice = elem.as_slice();
                            if layered_is_object(elem_slice)
                                && let Some(type_name) =
                                    resolve_layered_typename(elem_slice, schema)
                                && tc.iter().any(|tc| tc.as_str() == type_name)
                            {
                                parent.push(CompactPathElement::Index(i));
                                iterate_path_compact_layered(
                                    schema,
                                    parent,
                                    path,
                                    key_indices,
                                    elem_slice,
                                    f,
                                );
                                parent.pop();
                            }
                        }
                    }
                }
            } else if layered_is_object(layers) {
                let child = resolve_layered_key(layers, k.as_str());
                if !child.is_empty() {
                    parent.push(CompactPathElement::Key(k_idx));
                    iterate_path_compact_layered(
                        schema,
                        parent,
                        &path[1..],
                        &key_indices[1..],
                        child.as_slice(),
                        f,
                    );
                    parent.pop();
                }
            } else if let Some(len) = layered_array_len(layers) {
                for i in 0..len {
                    let elem = resolve_layered_index(layers, i);
                    parent.push(CompactPathElement::Index(i));
                    iterate_path_compact_layered(
                        schema,
                        parent,
                        path,
                        key_indices,
                        elem.as_slice(),
                        f,
                    );
                    parent.pop();
                }
            }
        }
        Some(PathElement::Fragment(name)) => {
            if layered_is_object_of_type(layers, schema, name) {
                iterate_path_compact_layered(
                    schema,
                    parent,
                    &path[1..],
                    &key_indices[1..],
                    layers,
                    f,
                );
            } else if let Some(len) = layered_array_len(layers) {
                for i in 0..len {
                    let elem = resolve_layered_index(layers, i);
                    parent.push(CompactPathElement::Index(i));
                    iterate_path_compact_layered(
                        schema,
                        parent,
                        path,
                        key_indices,
                        elem.as_slice(),
                        f,
                    );
                    parent.pop();
                }
            }
        }
    }
}

pub(crate) fn select_values_and_compact_paths<'a, F>(
    data: &'a Value,
    schema: &Schema,
    path: &'a Path,
    keys: &mut Vec<ByteString>,
    mut f: F,
) where
    F: FnMut(&[CompactPathElement], &'a Value),
{
    let mut key_indices = Vec::with_capacity(path.0.len());
    for elem in &path.0 {
        if let PathElement::Key(k, _) = elem {
            let idx = if let Some(pos) = keys.iter().position(|existing| existing.as_str() == k.as_str()) {
                pos as u32
            } else {
                let idx = keys.len() as u32;
                keys.push(ByteString::from(k.as_str()));
                idx
            };
            key_indices.push(idx);
        } else {
            key_indices.push(u32::MAX);
        }
    }

    let mut parent = Vec::with_capacity(path.0.len());
    iterate_path_compact(schema, &mut parent, &path.0, &key_indices, data, &mut f);
}

fn iterate_path_compact<'a, F>(
    schema: &Schema,
    parent: &mut Vec<CompactPathElement>,
    path: &'a [PathElement],
    key_indices: &[u32],
    data: &'a Value,
    f: &mut F,
) where
    F: FnMut(&[CompactPathElement], &'a Value),
{
    match path.first() {
        None => f(parent, data),
        Some(PathElement::Flatten(type_conditions)) => {
            if let Some(array) = data.as_array() {
                for (i, value) in array.iter().enumerate() {
                    if let Some(tc) = type_conditions {
                        if !tc.is_empty() {
                            if let Value::Object(o) = value
                                && let Some(Value::String(type_name)) = o.get("__typename")
                                && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                            {
                                parent.push(CompactPathElement::Index(i));
                                iterate_path_compact(
                                    schema,
                                    parent,
                                    &path[1..],
                                    &key_indices[1..],
                                    value,
                                    f,
                                );
                                parent.pop();
                            }

                            if let Value::Array(array) = value {
                                for (i, value) in array.iter().enumerate() {
                                    if let Value::Object(o) = value
                                        && let Some(Value::String(type_name)) = o.get("__typename")
                                        && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                                    {
                                        parent.push(CompactPathElement::Index(i));
                                        iterate_path_compact(
                                            schema,
                                            parent,
                                            &path[1..],
                                            &key_indices[1..],
                                            value,
                                            f,
                                        );
                                        parent.pop();
                                    }
                                }
                            }
                        }
                    } else {
                        parent.push(CompactPathElement::Index(i));
                        iterate_path_compact(
                            schema,
                            parent,
                            &path[1..],
                            &key_indices[1..],
                            value,
                            f,
                        );
                        parent.pop();
                    }
                }
            }
        }
        Some(PathElement::Index(i)) => {
            if let Value::Array(a) = data
                && let Some(value) = a.get(*i)
            {
                parent.push(CompactPathElement::Index(*i));
                iterate_path_compact(schema, parent, &path[1..], &key_indices[1..], value, f);
                parent.pop();
            }
        }
        Some(PathElement::Key(k, type_conditions)) => {
            let k_idx = key_indices[0];
            if let Some(tc) = type_conditions {
                if !tc.is_empty() {
                    if let Value::Object(o) = data {
                        if let Some(value) = o.get(k.as_str())
                            && let Some(Value::String(type_name)) = value.get("__typename")
                            && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                        {
                            parent.push(CompactPathElement::Key(k_idx));
                            iterate_path_compact(
                                schema,
                                parent,
                                &path[1..],
                                &key_indices[1..],
                                value,
                                f,
                            );
                            parent.pop();
                        }
                    } else if let Value::Array(array) = data {
                        for (i, value) in array.iter().enumerate() {
                            if let Value::Object(o) = value
                                && let Some(Value::String(type_name)) = o.get("__typename")
                                && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                            {
                                parent.push(CompactPathElement::Index(i));
                                iterate_path_compact(schema, parent, path, key_indices, value, f);
                                parent.pop();
                            }
                        }
                    }
                }
            } else if let Value::Object(o) = data {
                if let Some(value) = o.get(k.as_str()) {
                    parent.push(CompactPathElement::Key(k_idx));
                    iterate_path_compact(schema, parent, &path[1..], &key_indices[1..], value, f);
                    parent.pop();
                }
            } else if let Value::Array(array) = data {
                for (i, value) in array.iter().enumerate() {
                    parent.push(CompactPathElement::Index(i));
                    iterate_path_compact(schema, parent, path, key_indices, value, f);
                    parent.pop();
                }
            }
        }
        Some(PathElement::Fragment(name)) => {
            if data.is_object_of_type(schema, name) {
                iterate_path_compact(schema, parent, &path[1..], &key_indices[1..], data, f);
            } else if let Value::Array(array) = data {
                for (i, value) in array.iter().enumerate() {
                    parent.push(CompactPathElement::Index(i));
                    iterate_path_compact(schema, parent, path, key_indices, value, f);
                    parent.pop();
                }
            }
        }
    }
}

fn iterate_path<'a, F>(
    schema: &Schema,
    parent: &mut Path,
    path: &'a [PathElement],
    data: &'a Value,
    f: &mut F,
) where
    F: FnMut(&Path, &'a Value),
{
    match path.first() {
        None => f(parent, data),
        Some(PathElement::Flatten(type_conditions)) => {
            if let Some(array) = data.as_array() {
                for (i, value) in array.iter().enumerate() {
                    if let Some(tc) = type_conditions {
                        if !tc.is_empty() {
                            if let Value::Object(o) = value
                                && let Some(Value::String(type_name)) = o.get("__typename")
                                && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                            {
                                parent.push(PathElement::Index(i));
                                iterate_path(schema, parent, &path[1..], value, f);
                                parent.pop();
                            }

                            if let Value::Array(array) = value {
                                for (i, value) in array.iter().enumerate() {
                                    if let Value::Object(o) = value
                                        && let Some(Value::String(type_name)) = o.get("__typename")
                                        && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                                    {
                                        parent.push(PathElement::Index(i));
                                        iterate_path(schema, parent, &path[1..], value, f);
                                        parent.pop();
                                    }
                                }
                            }
                        }
                    } else {
                        parent.push(PathElement::Index(i));
                        iterate_path(schema, parent, &path[1..], value, f);
                        parent.pop();
                    }
                }
            }
        }
        Some(PathElement::Index(i)) => {
            if let Value::Array(a) = data
                && let Some(value) = a.get(*i)
            {
                parent.push(PathElement::Index(*i));
                iterate_path(schema, parent, &path[1..], value, f);
                parent.pop();
            }
        }
        Some(PathElement::Key(k, type_conditions)) => {
            if let Some(tc) = type_conditions {
                if !tc.is_empty() {
                    if let Value::Object(o) = data {
                        if let Some(value) = o.get(k.as_str())
                            && let Some(Value::String(type_name)) = value.get("__typename")
                            && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                        {
                            parent.push(PathElement::Key(k.to_string(), None));
                            iterate_path(schema, parent, &path[1..], value, f);
                            parent.pop();
                        }
                    } else if let Value::Array(array) = data {
                        for (i, value) in array.iter().enumerate() {
                            if let Value::Object(o) = value
                                && let Some(Value::String(type_name)) = o.get("__typename")
                                && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                            {
                                parent.push(PathElement::Index(i));
                                iterate_path(schema, parent, path, value, f);
                                parent.pop();
                            }
                        }
                    }
                }
            } else if let Value::Object(o) = data {
                if let Some(value) = o.get(k.as_str()) {
                    parent.push(PathElement::Key(k.to_string(), None));
                    iterate_path(schema, parent, &path[1..], value, f);
                    parent.pop();
                }
            } else if let Value::Array(array) = data {
                for (i, value) in array.iter().enumerate() {
                    parent.push(PathElement::Index(i));
                    iterate_path(schema, parent, path, value, f);
                    parent.pop();
                }
            }
        }
        Some(PathElement::Fragment(name)) => {
            if data.is_object_of_type(schema, name) {
                // Note that (not unlike `Flatten`) we do not include the fragment in the `parent`
                // path, because we want that path to be a "pure" response path. Fragments in path
                // are used to essentially create a type-based choice in a "selection" path, but
                // `parent` is a direct path to a specific position in the value and do not need
                // fragments.
                iterate_path(schema, parent, &path[1..], data, f);
            } else if let Value::Array(array) = data {
                for (i, value) in array.iter().enumerate() {
                    parent.push(PathElement::Index(i));
                    iterate_path(schema, parent, path, value, f);
                    parent.pop();
                }
            }
        }
    }
}

fn iterate_path_mut<'a, F>(
    schema: &Schema,
    parent: &mut Path,
    path: &'a [PathElement],
    data: &'a mut Value,
    f: &mut F,
) where
    F: FnMut(&Path, &'a mut Value),
{
    match path.first() {
        None => f(parent, data),
        Some(PathElement::Flatten(type_conditions)) => {
            if let Some(array) = data.as_array_mut() {
                for (i, value) in array.iter_mut().enumerate() {
                    if let Some(tc) = type_conditions {
                        if !tc.is_empty()
                            && let Value::Object(o) = value
                            && let Some(Value::String(type_name)) = o.get("__typename")
                            && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                        {
                            parent.push(PathElement::Index(i));
                            iterate_path_mut(schema, parent, &path[1..], value, f);
                            parent.pop();
                        }
                    } else {
                        parent.push(PathElement::Index(i));
                        iterate_path_mut(schema, parent, &path[1..], value, f);
                        parent.pop();
                    }
                }
            }
        }
        Some(PathElement::Index(i)) => {
            if let Value::Array(a) = data
                && let Some(value) = a.get_mut(*i)
            {
                parent.push(PathElement::Index(*i));
                iterate_path_mut(schema, parent, &path[1..], value, f);
                parent.pop();
            }
        }
        Some(PathElement::Key(k, type_conditions)) => {
            if let Some(tc) = type_conditions {
                if !tc.is_empty() {
                    if let Value::Object(o) = data {
                        if let Some(value) = o.get_mut(k.as_str())
                            && let Some(Value::String(type_name)) = value.get("__typename")
                            && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                        {
                            parent.push(PathElement::Key(k.to_string(), None));
                            iterate_path_mut(schema, parent, &path[1..], value, f);
                            parent.pop();
                        }
                    } else if let Value::Array(array) = data {
                        for (i, value) in array.iter_mut().enumerate() {
                            if let Value::Object(o) = value
                                && let Some(Value::String(type_name)) = o.get("__typename")
                                && tc.iter().any(|tc| tc.as_str() == type_name.as_str())
                            {
                                parent.push(PathElement::Index(i));
                                iterate_path_mut(schema, parent, path, value, f);
                                parent.pop();
                            }
                        }
                    }
                }
            } else if let Value::Object(o) = data {
                if let Some(value) = o.get_mut(k.as_str()) {
                    parent.push(PathElement::Key(k.to_string(), None));
                    iterate_path_mut(schema, parent, &path[1..], value, f);
                    parent.pop();
                }
            } else if let Value::Array(array) = data {
                for (i, value) in array.iter_mut().enumerate() {
                    parent.push(PathElement::Index(i));
                    iterate_path_mut(schema, parent, path, value, f);
                    parent.pop();
                }
            }
        }
        Some(PathElement::Fragment(name)) => {
            if data.is_object_of_type(schema, name) {
                // Note that (not unlike `Flatten`) we do not include the fragment in the `parent`
                // path, because we want that path to be a "pure" response path. Fragments in path
                // are used to essentially create a type-based choice in a "selection" path, but
                // `parent` is a direct path to a specific position in the value and do not need
                // fragments.
                iterate_path_mut(schema, parent, &path[1..], data, f);
            } else if let Value::Array(array) = data {
                for (i, value) in array.iter_mut().enumerate() {
                    parent.push(PathElement::Index(i));
                    iterate_path_mut(schema, parent, path, value, f);
                    parent.pop();
                }
            }
        }
    }
}

/// A GraphQL path element that is composes of strings or numbers.
/// e.g `/book/3/name`
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Hash)]
#[serde(untagged)]
pub enum PathElement {
    /// A path element that given an array will flatmap the content.
    #[serde(
        deserialize_with = "deserialize_flatten",
        serialize_with = "serialize_flatten"
    )]
    Flatten(Option<TypeConditions>),

    /// An index path element.
    Index(usize),

    /// A fragment application
    #[serde(
        deserialize_with = "deserialize_fragment",
        serialize_with = "serialize_fragment"
    )]
    Fragment(String),

    /// A key path element.
    #[serde(deserialize_with = "deserialize_key", serialize_with = "serialize_key")]
    Key(String, Option<TypeConditions>),
}

type TypeConditions = Vec<String>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResponsePathElement<'a> {
    /// An index path element.
    Index(usize),

    /// A key path element.
    Key(&'a str),
}

fn deserialize_flatten<'de, D>(deserializer: D) -> Result<Option<TypeConditions>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserializer.deserialize_str(FlattenVisitor)
}

struct FlattenVisitor;

impl serde::de::Visitor<'_> for FlattenVisitor {
    type Value = Option<TypeConditions>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(
            formatter,
            "a string that is '@', potentially followed by type conditions"
        )
    }

    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        let (path_element, type_conditions) = split_path_element_and_type_conditions(s);
        if path_element == "@" {
            Ok(type_conditions)
        } else {
            Err(serde::de::Error::invalid_value(
                serde::de::Unexpected::Str(s),
                &self,
            ))
        }
    }
}

fn serialize_flatten<S>(
    type_conditions: &Option<TypeConditions>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let tc_string = if let Some(c) = type_conditions {
        format!("|[{}]", c.join(","))
    } else {
        "".to_string()
    };
    let res = format!("@{tc_string}");
    serializer.serialize_str(res.as_str())
}

fn deserialize_key<'de, D>(deserializer: D) -> Result<(String, Option<TypeConditions>), D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserializer.deserialize_str(KeyVisitor)
}

struct KeyVisitor;

impl serde::de::Visitor<'_> for KeyVisitor {
    type Value = (String, Option<TypeConditions>);

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(
            formatter,
            "a string, potentially followed by type conditions"
        )
    }

    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(split_path_element_and_type_conditions(s))
    }
}

fn serialize_key<S>(
    key: &String,
    type_conditions: &Option<TypeConditions>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let tc_string = if let Some(c) = type_conditions {
        format!("|[{}]", c.join(","))
    } else {
        "".to_string()
    };
    let res = format!("{key}{tc_string}");
    serializer.serialize_str(res.as_str())
}

fn deserialize_fragment<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserializer.deserialize_str(FragmentVisitor)
}

struct FragmentVisitor;

impl serde::de::Visitor<'_> for FragmentVisitor {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "a string that begins with '... on '")
    }

    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        s.strip_prefix(FRAGMENT_PREFIX)
            .map(|v| v.to_string())
            .ok_or_else(|| serde::de::Error::invalid_value(serde::de::Unexpected::Str(s), &self))
    }
}

fn serialize_fragment<S>(name: &String, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(format!("{FRAGMENT_PREFIX}{name}").as_str())
}

fn flatten_from_str(s: &str) -> Result<PathElement, String> {
    let (path_element, type_conditions) = split_path_element_and_type_conditions(s);
    if path_element != "@" {
        return Err("invalid flatten".to_string());
    }
    Ok(PathElement::Flatten(type_conditions))
}

fn key_from_str(s: &str) -> Result<PathElement, String> {
    let (key, type_conditions) = split_path_element_and_type_conditions(s);
    Ok(PathElement::Key(key, type_conditions))
}

/// A path into the result document.
///
/// This can be composed of strings and numbers
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, Default, Hash)]
#[serde(transparent)]
pub struct Path(pub Vec<PathElement>);

impl Path {
    pub fn from_slice<T: AsRef<str>>(s: &[T]) -> Self {
        Self(
            s.iter()
                .map(|x| x.as_ref())
                .map(|s| {
                    if let Ok(index) = s.parse::<usize>() {
                        PathElement::Index(index)
                    } else if s.contains('@') {
                        flatten_from_str(s).unwrap_or(PathElement::Flatten(None))
                    } else {
                        s.strip_prefix(FRAGMENT_PREFIX).map_or_else(
                            || key_from_str(s).unwrap_or(PathElement::Key(s.to_string(), None)),
                            |name| PathElement::Fragment(name.to_string()),
                        )
                    }
                })
                .collect(),
        )
    }

    pub fn from_response_slice(s: &[ResponsePathElement]) -> Self {
        Self(
            s.iter()
                .map(|x| match x {
                    ResponsePathElement::Index(index) => PathElement::Index(*index),
                    ResponsePathElement::Key(s) => PathElement::Key(s.to_string(), None),
                })
                .collect(),
        )
    }

    pub fn iter(&self) -> impl Iterator<Item = &PathElement> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn empty() -> Path {
        Path(Default::default())
    }

    pub fn parent(&self) -> Option<Path> {
        if self.is_empty() {
            None
        } else {
            Some(Path(self.iter().take(self.len() - 1).cloned().collect()))
        }
    }

    pub fn join(&self, other: impl AsRef<Self>) -> Self {
        let other = other.as_ref();
        let mut new = Vec::with_capacity(self.len() + other.len());
        new.extend(self.iter().cloned());
        new.extend(other.iter().cloned());
        Path(new)
    }

    pub fn push(&mut self, element: PathElement) {
        self.0.push(element)
    }

    pub fn pop(&mut self) -> Option<PathElement> {
        self.0.pop()
    }

    pub fn last(&self) -> Option<&PathElement> {
        self.0.last()
    }

    pub fn last_key(&mut self) -> Option<String> {
        self.0.last().and_then(|elem| match elem {
            PathElement::Key(key, type_conditions) => {
                let mut tc = String::new();
                if let Some(c) = type_conditions {
                    tc = format!("|[{}]", c.join(","));
                };
                Some(format!("{key}{tc}"))
            }
            _ => None,
        })
    }

    pub fn starts_with(&self, other: &Path) -> bool {
        self.0.starts_with(&other.0[..])
    }

    // Removes the empty key if at root (used for TypedConditions)
    pub fn remove_empty_key_root(&self) -> Self {
        if let Some(PathElement::Key(k, type_conditions)) = self.0.first()
            && k.is_empty()
            && type_conditions.is_none()
        {
            return Path(self.iter().skip(1).cloned().collect());
        }

        self.clone()
    }

    // Checks whether self and other are equal if PathElement::Flatten and PathElement::Index are
    // treated as equal, and PathElement::Key type conditions are ignored.
    //
    // Type conditions on a `Key` only matter while a path is still being matched against live,
    // still-typed data (see `iterate_path`, which strips them once matched: they're a filter
    // applied once, not part of a materialized path's identity). By the time we're comparing an
    // error's declared path (which can still carry a type condition from the query plan) against
    // the real per-entity paths a fetch actually produced, every candidate path already satisfies
    // whatever type condition applied, so a `Key` with a type condition and a `Key` without one at
    // the same position denote the same location and must compare equal here.
    pub fn equal_if_flattened(&self, other: &Path) -> bool {
        if self.len() != other.len() {
            return false;
        }

        for (elem1, elem2) in self.iter().zip(other.iter()) {
            let equal_elements = match (elem1, elem2) {
                (PathElement::Index(_), PathElement::Flatten(_)) => true,
                (PathElement::Flatten(_), PathElement::Index(_)) => true,
                (PathElement::Key(k1, _), PathElement::Key(k2, _)) => k1 == k2,
                (elem1, elem2) => elem1 == elem2,
            };
            if !equal_elements {
                return false;
            }
        }

        true
    }
}

impl FromIterator<PathElement> for Path {
    fn from_iter<T: IntoIterator<Item = PathElement>>(iter: T) -> Self {
        Path(iter.into_iter().collect())
    }
}

impl AsRef<Path> for Path {
    fn as_ref(&self) -> &Path {
        self
    }
}

impl<T> From<T> for Path
where
    T: AsRef<str>,
{
    fn from(s: T) -> Self {
        Self(
            s.as_ref()
                .split('/')
                .map(|s| {
                    if let Ok(index) = s.parse::<usize>() {
                        PathElement::Index(index)
                    } else if s.contains('@') {
                        flatten_from_str(s).unwrap()
                    } else {
                        s.strip_prefix(FRAGMENT_PREFIX).map_or_else(
                            || key_from_str(s).unwrap_or(PathElement::Key(s.to_string(), None)),
                            |name| PathElement::Fragment(name.to_string()),
                        )
                    }
                })
                .collect(),
        )
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for element in self.iter() {
            write!(f, "/")?;
            match element {
                PathElement::Index(index) => write!(f, "{index}")?,
                PathElement::Key(key, type_conditions) => {
                    write!(f, "{key}")?;
                    if let Some(c) = type_conditions {
                        write!(f, "|[{}]", c.join(","))?;
                    };
                }
                PathElement::Flatten(type_conditions) => {
                    write!(f, "@")?;
                    if let Some(c) = type_conditions {
                        write!(f, "|[{}]", c.join(","))?;
                    };
                }
                PathElement::Fragment(name) => {
                    write!(f, "{FRAGMENT_PREFIX}{name}")?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json_bytes::json;

    use super::*;

    macro_rules! assert_is_subset {
        ($a:expr, $b:expr $(,)?) => {
            assert!($a.is_subset(&$b));
        };
    }

    macro_rules! assert_is_not_subset {
        ($a:expr, $b:expr $(,)?) => {
            assert!(!$a.is_subset(&$b));
        };
    }

    /// Functions that walk on path needs a schema to handle potential fragment (type conditions) in
    /// the path, and so we use the following simple schema for tests. Note however that tests that
    /// don't use fragments in the path essentially ignore this schema.
    fn test_schema() -> Schema {
        Schema::parse(
            r#"
           schema
             @link(url: "https://specs.apollo.dev/link/v1.0")
             @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
           {
             query: Query
           }

           directive @join__graph(name: String!, url: String!) on ENUM_VALUE
           directive @link( url: String as: String for: link__Purpose import: [link__Import]) repeatable on SCHEMA
           scalar link__Import

           enum join__Graph {
             FAKE @join__graph(name:"fake" url: "http://localhost:4001/fake")
           }

           enum link__Purpose {
             SECURITY
             EXECUTION
           }

           type Query {
             i: [I]
           }

           interface I {
             x: Int
           }

           type A implements I {
             x: Int
           }

           type B {
             y: Int
           }
        "#,
            &Default::default(),
        )
        .unwrap()
    }

    fn select_values<'a>(
        schema: &Schema,
        path: &'a Path,
        data: &'a Value,
    ) -> Result<Vec<&'a Value>, FetchError> {
        let mut v = Vec::new();
        data.select_values_and_paths(schema, path, |_path, value| {
            v.push(value);
        });
        Ok(v)
    }

    #[test]
    fn test_get_at_path() {
        let schema = test_schema();
        let json = json!({"obj":{"arr":[{"prop1":1},{"prop1":2}]}});
        let path = Path::from("obj/arr/1/prop1");
        let result = select_values(&schema, &path, &json).unwrap();
        assert_eq!(result, vec![&Value::Number(2.into())]);
    }

    #[test]
    fn test_get_at_path_flatmap() {
        let schema = test_schema();
        let json = json!({"obj":{"arr":[{"prop1":1},{"prop1":2}]}});
        let path = Path::from("obj/arr/@");
        let result = select_values(&schema, &path, &json).unwrap();
        assert_eq!(result, vec![&json!({"prop1":1}), &json!({"prop1":2})]);
    }

    #[test]
    fn test_get_at_path_flatmap_nested() {
        let schema = test_schema();
        let json = json!({
            "obj": {
                "arr": [
                    {
                        "prop1": [
                            {"prop2": {"prop3": 1}, "prop4": -1},
                            {"prop2": {"prop3": 2}, "prop4": -2},
                        ],
                    },
                    {
                        "prop1": [
                            {"prop2": {"prop3": 3}, "prop4": -3},
                            {"prop2": {"prop3": 4}, "prop4": -4},
                        ],
                    },
                ],
            },
        });
        let path = Path::from("obj/arr/@/prop1/@/prop2");
        let result = select_values(&schema, &path, &json).unwrap();
        assert_eq!(
            result,
            vec![
                &json!({"prop3":1}),
                &json!({"prop3":2}),
                &json!({"prop3":3}),
                &json!({"prop3":4}),
            ],
        );
    }

    #[test]
    fn test_deep_merge() {
        let mut json = json!({"obj":{"arr":[{"prop1":1},{"prop2":2}]}});
        json.deep_merge(json!({"obj":{"arr":[{"prop1":2,"prop3":3},{"prop4":4}]}}));
        assert_eq!(
            json,
            json!({"obj":{"arr":[{"prop1":2, "prop3":3},{"prop2":2, "prop4":4}]}})
        );
    }

    #[test]
    fn interface_typename_merging() {
        let schema = Schema::parse(
                r#"
            schema
                @link(url: "https://specs.apollo.dev/link/v1.0")
                @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
                query: Query
            }
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE

            scalar link__Import
            scalar join__FieldSet

            enum link__Purpose {
                SECURITY
                EXECUTION
            }

            enum join__Graph {
                TEST @join__graph(name: "test", url: "http://localhost:4001/graphql")
            }

            interface I {
                s: String
            }

            type C implements I {
                s: String
            }

            type Query {
                i: I
            }
        "#,
            &Default::default(),
        )
        .expect("valid schema");
        let mut response1 = json!({
            "__typename": "C"
        });
        let response2 = json!({
            "__typename": "I",
            "s": "data"
        });

        response1.type_aware_deep_merge(response2, &schema);

        assert_eq!(
            response1,
            json!({
                "__typename": "C",
                "s": "data"
            })
        );
    }

    #[test]
    fn test_is_subset_eq() {
        assert_is_subset!(
            json!({"obj":{"arr":[{"prop1":1},{"prop4":4}]}}),
            json!({"obj":{"arr":[{"prop1":1},{"prop4":4}]}}),
        );
    }

    #[test]
    fn test_is_subset_missing_pop() {
        assert_is_subset!(
            json!({"obj":{"arr":[{"prop1":1},{"prop4":4}]}}),
            json!({"obj":{"arr":[{"prop1":1,"prop3":3},{"prop4":4}]}}),
        );
    }

    #[test]
    fn test_is_subset_array_lengths_differ() {
        assert_is_not_subset!(
            json!({"obj":{"arr":[{"prop1":1}]}}),
            json!({"obj":{"arr":[{"prop1":1,"prop3":3},{"prop4":4}]}}),
        );
    }

    #[test]
    fn test_is_subset_extra_prop() {
        assert_is_not_subset!(
            json!({"obj":{"arr":[{"prop1":1,"prop3":3},{"prop4":4}]}}),
            json!({"obj":{"arr":[{"prop1":1},{"prop4":4}]}}),
        );
    }

    #[test]
    fn eq_and_ordered() {
        // test not objects
        assert!(json!([1, 2, 3]).eq_and_ordered(&json!([1, 2, 3])));
        assert!(!json!([1, 3, 2]).eq_and_ordered(&json!([1, 2, 3])));

        // test objects not nested
        assert!(json!({"foo":1,"bar":2}).eq_and_ordered(&json!({"foo":1,"bar":2})));
        assert!(!json!({"foo":1,"bar":2}).eq_and_ordered(&json!({"foo":1,"bar":3})));
        assert!(!json!({"foo":1,"bar":2}).eq_and_ordered(&json!({"foo":1,"bar":2,"baz":3})));
        assert!(!json!({"foo":1,"bar":2,"baz":3}).eq_and_ordered(&json!({"foo":1,"bar":2})));
        assert!(!json!({"bar":2,"foo":1}).eq_and_ordered(&json!({"foo":1,"bar":2})));

        // test objects nested
        assert!(json!({"baz":{"foo":1,"bar":2}}).eq_and_ordered(&json!({"baz":{"foo":1,"bar":2}})));
        assert!(
            !json!({"baz":{"bar":2,"foo":1}}).eq_and_ordered(&json!({"baz":{"foo":1,"bar":2}}))
        );
        assert!(!json!([1,{"bar":2,"foo":1},2]).eq_and_ordered(&json!([1,{"foo":1,"bar":2},2])));
    }

    #[test]
    fn test_from_path() {
        let json = json!([{"prop1":1},{"prop1":2}]);
        let path = Path::from("obj/arr");
        let result = Value::from_path(&path, json);
        assert_eq!(result, json!({"obj":{"arr":[{"prop1":1},{"prop1":2}]}}));
    }

    #[test]
    fn test_from_path_index() {
        let json = json!({"prop1":1});
        let path = Path::from("obj/arr/1");
        let result = Value::from_path(&path, json);
        assert_eq!(result, json!({"obj":{"arr":[null, {"prop1":1}]}}));
    }

    #[test]
    fn test_from_path_flatten() {
        let json = json!({"prop1":1});
        let path = Path::from("obj/arr/@/obj2");
        let result = Value::from_path(&path, json);
        assert_eq!(result, json!({"obj":{"arr":null}}));
    }

    #[test]
    fn test_equal_if_flattened_ignores_key_type_conditions() {
        // A fetch-level error's declared path (from the query plan) can retain a
        // type condition on a `Key` element when the fetch is reached through an abstract-typed
        // (interface/union) field, e.g. `.../node|[BlockBuilderCoreListingCollection]/collection`.
        // The real per-entity paths produced during execution never carry that type condition
        // (`iterate_path` strips it once matched). These must still compare equal, or a fetch-level
        // error (e.g. a subgraph timeout) silently fails to attach to any entity and is dropped.
        let declared_error_path =
            Path::from("edges/@/node|[BlockBuilderCoreListingCollection]/collection");
        let real_entity_path = Path::from("edges/3/node/collection");
        assert!(declared_error_path.equal_if_flattened(&real_entity_path));
        assert!(real_entity_path.equal_if_flattened(&declared_error_path));

        // Different key names must still not match, type condition or no.
        let different_key = Path::from("edges/3/node/otherField");
        assert!(!declared_error_path.equal_if_flattened(&different_key));

        // Pre-existing Index/Flatten equivalence must still hold.
        let flatten_path = Path::from("edges/@/node/collection");
        let index_path = Path::from("edges/7/node/collection");
        assert!(flatten_path.equal_if_flattened(&index_path));
    }

    #[test]
    fn test_is_object_of_type() {
        let schema = test_schema();

        // Basic matching
        assert!(json!({ "__typename": "A", "x": "42"}).is_object_of_type(&schema, "A"));

        // Matching with subtyping
        assert!(json!({ "__typename": "A", "x": "42"}).is_object_of_type(&schema, "I"));

        // Matching when missing __typename (see comment on the method declaration).
        assert!(json!({ "x": "42"}).is_object_of_type(&schema, "A"));

        // Non-matching because not an object
        assert!(!json!([{ "__typename": "A", "x": "42"}]).is_object_of_type(&schema, "A"));
        assert!(!json!("foo").is_object_of_type(&schema, "I"));
        assert!(!json!(42).is_object_of_type(&schema, "I"));

        // Non-matching because not of the asked type.
        assert!(!json!({ "__typename": "B", "y": "42"}).is_object_of_type(&schema, "A"));
        assert!(!json!({ "__typename": "B", "y": "42"}).is_object_of_type(&schema, "I"));
    }

    #[test]
    fn test_get_at_path_with_conditions() {
        let schema = test_schema();
        let json = json!({
            "i": [
                {
                    "__typename": "A",
                    "x": 0,
                },
                {
                    "__typename": "B",
                    "y": 1,
                },
                {
                    "__typename": "B",
                    "y": 2,
                },
                {
                    "__typename": "A",
                    "x": 3,
                },
            ],
        });
        let path = Path::from("i/... on A");
        let result = select_values(&schema, &path, &json).unwrap();
        assert_eq!(
            result,
            vec![
                &json!({
                    "__typename": "A",
                    "x": 0,
                }),
                &json!({
                    "__typename": "A",
                    "x": 3,
                }),
            ],
        );
    }

    #[test]
    fn path_serde_json() {
        let path: Path = serde_json::from_str(
            r#"[
            "k",
            "... on T",
            "@",
            "arr",
            3
        ]"#,
        )
        .unwrap();
        assert_eq!(
            path.0,
            vec![
                PathElement::Key("k".to_string(), None),
                PathElement::Fragment("T".to_string()),
                PathElement::Flatten(None),
                PathElement::Key("arr".to_string(), None),
                PathElement::Index(3),
            ]
        );

        assert_eq!(
            serde_json::to_string(&path).unwrap(),
            "[\"k\",\"... on T\",\"@\",\"arr\",3]",
        );
    }

    #[test]
    fn test_layered_overlay_matches_type_aware_deep_merge() {
        let schema = test_schema();
        let base = json!({
            "items": [
                { "__typename": "A", "id": "1", "price": 100 },
                { "__typename": "I", "id": "2", "price": 200 }
            ]
        });
        let delta = json!({
            "items": [
                { "__typename": "I", "weight": 10, "price": null },
                { "__typename": "A", "weight": 20 },
                { "__typename": "B", "id": "3" }
            ]
        });

        let mut merged = base.clone();
        merged.type_aware_deep_merge(delta.clone(), &schema);

        let path = Path(vec![
            PathElement::Key("items".to_string(), None),
            PathElement::Flatten(None),
        ]);
        let layers = [&base, &delta];

        let mut keys = Vec::new();
        let mut results = Vec::new();
        select_values_and_compact_paths_layered(&layers, &schema, &path, &mut keys, |p, leaf| {
            let typename = resolve_layered_typename(leaf, &schema).map(str::to_string);
            let price = resolve_layered_key(leaf, "price");
            let price_val = if price.is_empty() {
                None
            } else {
                Some(materialize_layers(price.as_slice(), &schema))
            };
            let weight = resolve_layered_key(leaf, "weight");
            let weight_val = if weight.is_empty() {
                None
            } else {
                Some(materialize_layers(weight.as_slice(), &schema))
            };
            results.push((p.to_vec(), typename, price_val, weight_val));
        });

        assert_eq!(results.len(), 3);
        // Item 0: concrete subtype "A" preserved over interface "I"; null price does not overwrite 100
        assert_eq!(results[0].1.as_deref(), Some("A"));
        assert_eq!(results[0].2, Some(json!(100)));
        assert_eq!(results[0].3, Some(json!(10)));
        // Item 1: concrete subtype "A" overwrites interface "I"
        assert_eq!(results[1].1.as_deref(), Some("A"));
        assert_eq!(results[1].2, Some(json!(200)));
        assert_eq!(results[1].3, Some(json!(20)));
        // Item 2: only present in delta (longer array)
        assert_eq!(results[2].1.as_deref(), Some("B"));
        assert_eq!(results[2].2, None);
        assert_eq!(results[2].3, None);

        assert_eq!(materialize_layers(&layers, &schema), merged);
    }
}
