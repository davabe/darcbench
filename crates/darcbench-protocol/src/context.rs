//! Preserve the JSON representation of a module context while holding
//! potentially hundreds of thousands of small timer objects in typed arrays.

use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Number, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::{Index, IndexMut};
use std::sync::{Arc, OnceLock};

const PROBES: &str = "calibration_probes";

/// A module's JSON object, including any unknown fields.
///
/// Clones share immutable calibration data and any fields deduplicated by
/// [`crate::ModuleResult::share_repeated_context`]. Reading individual traces and
/// serializing the object leave the full JSON tree unallocated. Accessing
/// the entire timer table through [`Self::get`] builds it on demand.
/// Indexing a missing key panics, as with [`serde_json::Map`].
///
/// ```
/// use darcbench_protocol::ModuleContext;
/// use serde_json::{json, Map, Value};
/// let mut fields = Map::new();
/// fields.insert("threads".to_owned(), json!(4));
/// let mut context: ModuleContext = fields.clone().into();
/// assert_eq!(context.get("threads"), fields.get("threads"));
/// context["threads"] = json!(8);
/// let updated: Map<String, Value> = context.into();
/// assert_eq!(updated["threads"], 8);
/// ```
#[derive(Default, Clone, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ModuleContext(BTreeMap<String, Field>);

#[derive(Debug, Clone)]
enum Field {
    Plain(Value),
    // Repeated nested settings stay immutable until the first write.
    Shared(Arc<Value>),
    Compact(Arc<Probes>),
}

impl<'de> Deserialize<'de> for ModuleContext {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Map::<String, Value>::deserialize(d)?.into())
    }
}

#[derive(Debug)]
struct Probes {
    // Completed traces cannot grow, including on a clone.
    data: BTreeMap<String, Box<[Batch]>>,
    expanded: OnceLock<Value>,
}

// Keep the alphabetical order, and retain the original JSON Number variant.
#[derive(Debug, PartialEq, Serialize)]
struct Batch {
    elapsed_ms: Elapsed,
    iterations: u64,
}

// Early probes usually record one floating-point time. Keep its bits
// inline without converting a signed or unsigned integer to a float.
#[derive(Debug, PartialEq, Serialize)]
#[serde(untagged)]
enum Elapsed {
    One([f64; 1]),
    Exact(Box<[Number]>),
}

impl Elapsed {
    fn parse(values: &[Value]) -> Option<Self> {
        if values.len() == 1 && values[0].is_f64() {
            return Some(Self::One([values[0].as_f64()?]));
        }
        Some(Self::Exact(
            values
                .iter()
                .map(|n| n.as_number().cloned())
                .collect::<Option<_>>()?,
        ))
    }

    fn values(&self) -> Vec<Value> {
        match self {
            Self::One([time]) => vec![Value::from(*time)],
            Self::Exact(xs) => xs.iter().cloned().map(Value::Number).collect(),
        }
    }
}

impl Batch {
    fn parse(v: &Value) -> Option<Self> {
        let batch = v.as_object()?;
        let elapsed = batch.get("elapsed_ms")?.as_array()?;
        if batch.len() != 2 || !(1..=3).contains(&elapsed.len()) {
            return None;
        }
        Some(Self {
            elapsed_ms: Elapsed::parse(elapsed)?,
            iterations: batch.get("iterations")?.as_u64()?,
        })
    }

    fn value(&self) -> Value {
        Value::Object(
            [
                ("elapsed_ms".into(), Value::Array(self.elapsed_ms.values())),
                ("iterations".into(), Value::from(self.iterations)),
            ]
            .into_iter()
            .collect(),
        )
    }
}

impl Probes {
    fn parse(v: &Value) -> Option<Self> {
        let map = v.as_object()?;
        if map.is_empty() {
            return None;
        }
        let mut data = BTreeMap::new();
        for (key, values) in map {
            let trace = values
                .as_array()?
                .iter()
                .map(Batch::parse)
                .collect::<Option<_>>()?;
            data.insert(key.clone(), trace);
        }
        Some(Self {
            data,
            expanded: OnceLock::new(),
        })
    }

    fn trace(v: &[Batch]) -> Value {
        Value::Array(v.iter().map(Batch::value).collect())
    }

    fn expand(&self) -> Value {
        Value::Object(
            self.data
                .iter()
                .map(|(k, v)| (k.clone(), Self::trace(v)))
                .collect(),
        )
    }

    fn detach(probes: &mut Arc<Self>) -> Value {
        // Reuse a cached tree if this is its last owner.
        Arc::get_mut(probes)
            .and_then(|unique| unique.expanded.take())
            .unwrap_or_else(|| probes.expand())
    }
}

// Value equality alone would collapse -0.0 and 0.0. Keep object order
// and compare floating point bits as well as the original number variant.
fn same_tree(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(i, j)| same_tree(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((k, i), (l, j))| k == l && same_tree(i, j))
        }
        (Value::Number(x), Value::Number(y)) => {
            x == y && x.as_f64().map(f64::to_bits) == y.as_f64().map(f64::to_bits)
        }
        _ => a == b,
    }
}

impl Field {
    fn new(key: &str, value: Value) -> Self {
        if key == PROBES {
            if let Some(probes) = Probes::parse(&value) {
                return Self::Compact(Arc::new(probes));
            }
        }
        Self::Plain(value)
    }

    fn get(&self) -> &Value {
        match self {
            Self::Shared(v) => v.as_ref(),
            Self::Plain(v) => v,
            Self::Compact(p) => p.expanded.get_or_init(|| p.expand()),
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::Plain(v) => v,
            Self::Shared(v) => Arc::unwrap_or_clone(v),
            Self::Compact(mut p) => Probes::detach(&mut p),
        }
    }

    fn get_mut(&mut self) -> &mut Value {
        if let Self::Shared(value) = self {
            return Arc::make_mut(value);
        }
        if let Self::Compact(probes) = self {
            *self = Self::Plain(Probes::detach(probes));
        }
        let Self::Plain(v) = self else { unreachable!() };
        v
    }
}

impl PartialEq for Field {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Compact(a), Self::Compact(b)) => a.data == b.data,
            _ => self.get() == other.get(),
        }
    }
}

impl Serialize for Field {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Shared(v) => v.as_ref().serialize(s),
            Self::Plain(v) => v.serialize(s),
            Self::Compact(p) => p.data.serialize(s),
        }
    }
}

impl ModuleContext {
    /// Start with an empty object.
    pub fn new() -> Self {
        Self::default()
    }

    /// Let identical arrays and objects share storage across two results.
    /// Reads, edits and serialization preserve the values in both contexts.
    /// Calibration traces keep their own representation.
    pub(crate) fn share_unchanged(&mut self, previous: &mut Self) {
        for (key, field) in &mut self.0 {
            let Field::Plain(current) = field else {
                continue;
            };
            if key == PROBES || !matches!(current, Value::Object(_) | Value::Array(_)) {
                continue;
            }
            let Some(old) = previous.0.get_mut(key) else {
                continue;
            };
            let existing = match old {
                Field::Plain(raw) if same_tree(raw, current) => {
                    let shared = Arc::new(raw.take());
                    *old = Field::Shared(Arc::clone(&shared));
                    shared
                }
                Field::Shared(shared) if same_tree(shared, current) => Arc::clone(shared),
                _ => continue,
            };
            *field = Field::Shared(existing);
        }
    }

    /// Number of traces and total timer records kept in typed form.
    /// Allows conservative headroom for a complete expansion.
    pub fn calibration_size(&self) -> Option<(usize, usize)> {
        if let Field::Compact(p) = self.0.get(PROBES)? {
            Some((p.data.len(), p.data.values().map(|v| v.len()).sum()))
        } else {
            None
        }
    }

    /// Number of calibration keys, including unrecognised layouts.
    pub fn calibration_len(&self) -> Option<usize> {
        match self.0.get(PROBES)? {
            Field::Compact(p) => Some(p.data.len()),
            field => Some(field.get().as_object()?.len()),
        }
    }

    /// Read one metric for verification without expanding adjacent traces.
    pub fn calibration_trace(&self, key: &str) -> Option<Cow<'_, Value>> {
        match self.0.get(PROBES)? {
            Field::Compact(p) => Some(Cow::Owned(Probes::trace(p.data.get(key)?))),
            field => Some(Cow::Borrowed(field.get().get(key)?)),
        }
    }

    /// Read a field as JSON. The value stays valid while the object is borrowed.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).map(Field::get)
    }

    /// Edit this instance, leaving previously cloned results unchanged.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.0.get_mut(key).map(Field::get_mut)
    }

    /// Insert a field, returning the previous value when present.
    pub fn insert(&mut self, key: String, value: Value) -> Option<Value> {
        let field = Field::new(&key, value);
        self.0.insert(key, field).map(Field::into_value)
    }

    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.0.remove(key).map(Field::into_value)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Iterate over field names without expanding any calibration data.
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &String> + ExactSizeIterator {
        self.0.keys()
    }

    /// Iterate in the same order as the JSON object written by the agent.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&String, &Value)> + ExactSizeIterator {
        self.0.iter().map(|(key, value)| (key, value.get()))
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &Value> + ExactSizeIterator {
        self.0.values().map(Field::get)
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<K: AsRef<str>> Index<K> for ModuleContext {
    type Output = Value;
    fn index(&self, k: K) -> &Value {
        self.0[k.as_ref()].get()
    }
}

impl<K: AsRef<str>> IndexMut<K> for ModuleContext {
    fn index_mut(&mut self, k: K) -> &mut Value {
        match self.get_mut(k.as_ref()) {
            Some(v) => v,
            None => panic!("missing context key"),
        }
    }
}

impl From<Map<String, Value>> for ModuleContext {
    fn from(map: Map<String, Value>) -> Self {
        map.into_iter().collect()
    }
}

impl From<ModuleContext> for Map<String, Value> {
    fn from(context: ModuleContext) -> Self {
        context.into_iter().collect()
    }
}

impl FromIterator<(String, Value)> for ModuleContext {
    fn from_iter<I: IntoIterator<Item = (String, Value)>>(iter: I) -> Self {
        let mut context = Self::new();
        context.extend(iter);
        context
    }
}

/// Consuming iterator. Only materializes fields requested by its caller.
pub struct IntoIter(std::collections::btree_map::IntoIter<String, Field>);

impl Iterator for IntoIter {
    type Item = (String, Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(key, field)| (key, field.into_value()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for IntoIter {}

impl IntoIterator for ModuleContext {
    type Item = (String, Value);
    type IntoIter = IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        IntoIter(self.0.into_iter())
    }
}

impl Extend<(String, Value)> for ModuleContext {
    fn extend<I: IntoIterator<Item = (String, Value)>>(&mut self, iter: I) {
        self.0.extend(iter.into_iter().map(|(key, value)| {
            let field = Field::new(&key, value);
            (key, field)
        }));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn context() -> Value {
        json!({
            "z":true,
            "a":"other information",
            "calibration_probes":{
                "b":[{"iterations":1,"elapsed_ms":[-0.0,2,u64::MAX]}],
                "a":[
                    {"iterations":2,"elapsed_ms":[2.5]},
                    {"iterations":u64::MAX,"elapsed_ms":[1e-12,3.0]}
                ]
            }
        })
    }

    fn compare(actual: &ModuleContext, expected: &Value) {
        assert_eq!(
            serde_json::to_vec(actual).unwrap(),
            serde_json::to_vec(expected).unwrap()
        );
        assert_eq!(
            serde_json::to_vec_pretty(actual).unwrap(),
            serde_json::to_vec_pretty(expected).unwrap()
        );
        assert_eq!(serde_json::to_value(actual).unwrap(), *expected);
    }

    #[test]
    fn probe_reads_and_serialization_do_not_expand_unrelated_calibration_objects() {
        let source = context();
        let bytes = serde_json::to_vec(&source).unwrap();
        let ctx: ModuleContext = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(ctx.calibration_size(), Some((2, 3)));
        assert_eq!(ctx.calibration_len(), Some(2));
        assert!(ctx.calibration_trace("unknown").is_none());
        for key in ["a", "b"] {
            let trace = ctx.calibration_trace(key).unwrap();
            assert_eq!(trace.as_ref(), &source[PROBES][key]);
            assert_eq!(
                serde_json::to_vec(trace.as_ref()).unwrap(),
                serde_json::to_vec(&source[PROBES][key]).unwrap()
            );
        }
        compare(&ctx, &source);
        let copy = ctx.clone();
        assert_eq!(ctx, copy);
        assert!(matches!(&ctx.0[PROBES],Field::Compact(p) if p.expanded.get().is_none()));
        assert_eq!(&ctx[PROBES], &source[PROBES]);
        assert_eq!(ctx, copy);
        compare(&ctx, &source);
    }

    #[test]
    fn mutation_detaches_one_context_and_preserves_all_other_fields() {
        let source = context();
        let mut edited = ModuleContext::from(source.as_object().unwrap().clone());
        let original = edited.clone();
        assert_eq!(&edited[PROBES], &source[PROBES]);
        edited.insert("unrelated".into(), json!({"raw":-0.0}));
        assert!(edited.calibration_size().is_some());
        assert_eq!(edited.remove("unrelated"), Some(json!({"raw":-0.0})));
        edited[PROBES]["a"][1]["elapsed_ms"][0] = json!(24);
        assert!(edited.calibration_size().is_none());
        assert_eq!(
            edited.calibration_trace("a").unwrap()[1]["elapsed_ms"][0],
            json!(24)
        );
        assert_ne!(edited, original);
        compare(&original, &source);
        edited[PROBES] = source[PROBES].clone();
        assert_eq!(edited, original);
        compare(&edited, &source);
        assert_eq!(edited.remove(PROBES), Some(source[PROBES].clone()));
        assert!(edited.calibration_trace("b").is_none());
        assert!(edited
            .insert(PROBES.into(), source[PROBES].clone())
            .is_none());
        assert_eq!(edited.calibration_size(), Some((2, 3)));
        let unpacked = Value::Object(edited.into_iter().collect());
        assert_eq!(
            serde_json::to_vec(&unpacked).unwrap(),
            serde_json::to_vec(&source).unwrap()
        );
    }

    #[test]
    fn map_access_preserves_sorted_keys_and_materializes_only_requested_fields() {
        let source = context();
        let fields = source.as_object().unwrap();
        let mut ctx = ModuleContext::new();
        ctx.extend(fields.clone());
        assert_eq!(ctx.len(), fields.len());
        assert!(ctx.keys().eq(fields.keys()));
        assert!(ctx.contains_key(PROBES));
        assert_eq!(ctx.iter().next(), fields.iter().next());
        assert!(matches!(&ctx.0[PROBES],Field::Compact(p) if p.expanded.get().is_none()));
        assert!(ctx.iter().eq(fields.iter()));
        assert!(ctx.values().rev().eq(fields.values().rev()));
        assert_eq!(Map::from(ctx.clone()), *fields);
        assert_eq!(ctx.get_mut(PROBES).unwrap(), &source[PROBES]);
        assert!(ctx.calibration_size().is_none());
        ctx.extend(fields.clone());
        assert_eq!(ctx.calibration_size(), Some((2, 3)));
        assert_eq!(ctx.clone().into_iter().len(), fields.len());
        assert_eq!(ctx.remove(PROBES), Some(source[PROBES].clone()));
        ctx.clear();
        assert!(ctx.is_empty());
    }

    #[test]
    fn other_layouts_keep_their_exact_original_data() {
        for value in [
            json!(null),
            json!({}),
            json!({"x":[[1, [0.1]]]}),
            json!({"x":[{"iterations":1,"elapsed_ms":[-0.0],"future":true}]}),
            json!({"x":[{"iterations":1.0,"elapsed_ms":[1]}]}),
            json!({"x":[{"iterations":-4,"elapsed_ms":[1]}]}),
            json!({"x":[{"iterations":3,"elapsed_ms":[]}]}),
            json!({"x":[{"iterations":3,"elapsed_ms":[1,2,3,4]}]}),
            json!({"x":[{"iterations":3,"elapsed_ms":[1,null]}]}),
            json!({"x":[{"iterations":3,"elapsed_ms":[1]},false]}),
        ] {
            let source = json!({"calibration_probes":value});
            let mut result: ModuleContext = serde_json::from_value(source.clone()).unwrap();
            assert_eq!(result.calibration_size(), None);
            compare(&result, &source);
            assert_eq!(result.remove(PROBES).unwrap(), source[PROBES]);
            assert!(result.is_empty());
        }
    }

    #[test]
    fn sharing_nested_settings_survives_clones_and_detaches_on_every_mutation() {
        let mut data = context();
        data["plan"] = json!({"bytes": 2048, "ratios": [2.1, -0.0]});
        data["domains"] = json!([{"size": 1024}, {"size": 512}]);
        let build = || ModuleContext::from(data.as_object().unwrap().clone());
        let mut a = build();
        let mut b = build();
        let mut c = build();
        b.share_unchanged(&mut a);
        c.share_unchanged(&mut b);
        for key in ["plan", "domains"] {
            assert!(std::ptr::eq(&a[key], &b[key]));
            assert!(std::ptr::eq(&a[key], &c[key]));
        }
        for item in [&a, &b, &c] {
            compare(item, &data);
            assert!(matches!(&item.0[PROBES], Field::Compact(p) if p.expanded.get().is_none()));
        }
        let copy = b.clone();
        a["plan"]["bytes"] = json!(64);
        c.get_mut("domains").unwrap()[1]["size"] = json!(256);
        assert_eq!(a.remove("domains"), Some(data["domains"].clone()));
        assert_eq!(
            c.insert("plan".into(), json!({})),
            Some(data["plan"].clone())
        );
        compare(&b, &data);
        b.clear();
        compare(&copy, &data);
        assert_eq!(Map::from(copy), *data.as_object().unwrap());
    }

    #[test]
    fn changes_in_nested_data_keep_their_exact_wire_representation() {
        let cases = [
            (json!(-0.0), json!(0.0)),
            (json!(1), json!(1.0)),
            (json!(u64::MAX), json!(u64::MAX - 1)),
            (json!([1, 2]), json!([1])),
            (json!({"first": 2}), json!({"last": 2})),
            (json!(false), Value::Null),
        ];
        for (left, right) in cases {
            let x = json!({"data": [null, {"nested": left}]});
            let y = json!({"data": [null, {"nested": right}]});
            let mut first = ModuleContext::from(x.as_object().unwrap().clone());
            let mut duplicate = first.clone();
            let mut latest = ModuleContext::from(y.as_object().unwrap().clone());
            latest.share_unchanged(&mut first);
            duplicate.share_unchanged(&mut first);
            latest.share_unchanged(&mut duplicate);
            assert!(std::ptr::eq(&first["data"], &duplicate["data"]));
            assert!(!std::ptr::eq(&first["data"], &latest["data"]));
            compare(&first, &x);
            compare(&duplicate, &x);
            compare(&latest, &y);
        }
    }

    #[test]
    fn single_timers_round_trip_zero_signs_extremes_and_integer_variants() {
        for value in [
            json!(0),
            json!(0.0),
            json!(-0.0),
            json!(i64::MIN),
            json!(u64::MAX),
            json!(f64::MAX),
            json!(f64::from_bits(1)),
            json!(0.12345678912345678),
        ] {
            let data = json!({"calibration_probes":{
                "one":[{"elapsed_ms":[value],"iterations":u64::MAX}],
                "many":[{"elapsed_ms":[value, -0.0, u64::MAX],"iterations":1}]
            }});
            let ctx = ModuleContext::from(data.as_object().unwrap().clone());
            assert_eq!(ctx.calibration_size(), Some((2, 2)));
            compare(&ctx, &data);
            let encoded = serde_json::to_vec(&ctx).unwrap();
            let parsed: ModuleContext = serde_json::from_slice(&encoded).unwrap();
            compare(&parsed, &data);
            assert_eq!(serde_json::to_vec(&Map::from(parsed)).unwrap(), encoded);
        }
    }
}
