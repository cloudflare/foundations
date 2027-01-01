use std::convert::Infallible;
use std::fmt;
use std::hash::{BuildHasher, Hash, RandomState};
use std::ops::Deref;
use std::sync::Arc;

use equivalent::Equivalent;
use indexmap::IndexMap;
use parking_lot::{MappedRwLockReadGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use serde::Serialize;

use crate::diagnostics::report_collect_error;
use crate::labels::{LabelError, to_label_pairs};
use crate::{MetricFamily, value::EncodeMetricValue};

// Adapted from prometools' `serde::Family`
// (https://github.com/nox/prometools, licensed MIT OR Apache-2.0).
/// A set of metrics differentiated by their label values.
///
/// Clones share the same metrics. Calling [`Family::get_or_create`] creates a
/// metric for a label set on first use and returns the existing metric on later
/// calls.
///
/// # Examples
///
/// ```
/// use foundations_metrics::{Counter, Family};
/// use serde::Serialize;
///
/// #[derive(Clone, Eq, Hash, PartialEq, Serialize)]
/// struct Labels {
///     method: &'static str,
///     status: u16,
/// }
///
/// let requests = Family::<Labels, Counter>::default();
/// let success = Labels {
///     method: "GET",
///     status: 200,
/// };
///
/// requests.get_or_create(&success).inc();
/// requests.get_or_create(&success).inc_by(2);
/// assert_eq!(requests.get_or_create(&success).get(), 3);
///
/// // Drop any returned guards before removing metrics from the family.
/// assert!(requests.remove(&success));
/// assert_eq!(requests.get_or_create(&success).get(), 0);
/// ```
pub struct Family<S, M, C = fn() -> M> {
    metrics: Arc<RwLock<IndexMap<S, M, RandomState>>>,
    constructor: C,
}

/// Read-only access to a metric stored in a [`Family`].
///
/// The family remains read-locked until this guard is dropped.
#[must_use = "if unused the family read lock will immediately unlock"]
pub struct FamilyMetricGuard<'a, M: ?Sized> {
    guard: MappedRwLockReadGuard<'a, M>,
}

impl<'a, M: ?Sized> FamilyMetricGuard<'a, M> {
    fn new(guard: MappedRwLockReadGuard<'a, M>) -> Self {
        Self { guard }
    }
}

impl<M: ?Sized> Deref for FamilyMetricGuard<'_, M> {
    type Target = M;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<M: ?Sized> AsRef<M> for FamilyMetricGuard<'_, M> {
    #[inline]
    fn as_ref(&self) -> &M {
        self
    }
}

impl<M: fmt::Debug + ?Sized> fmt::Debug for FamilyMetricGuard<'_, M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

impl<M: fmt::Display + ?Sized> fmt::Display for FamilyMetricGuard<'_, M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, formatter)
    }
}

/// Constructs metrics for a [`Family`].
///
/// Custom constructors are useful for metrics that need configuration when
/// created, such as histograms with a specific set of buckets.
pub trait MetricConstructor<M> {
    /// Creates a new metric.
    fn new_metric(&self) -> M;
}

impl<M, F> MetricConstructor<M> for F
where
    F: Fn() -> M,
{
    fn new_metric(&self) -> M {
        self()
    }
}

impl<S, M, C> Family<S, M, C> {
    /// Creates an empty family that uses `constructor` for new label sets.
    ///
    /// ```
    /// use foundations_metrics::{Counter, Family};
    ///
    /// let counters = Family::<&'static str, Counter, _>::new_with_constructor(|| {
    ///     let counter = Counter::default();
    ///     counter.inc_by(10);
    ///     counter
    /// });
    ///
    /// assert_eq!(counters.get_or_create(&"priority").get(), 10);
    /// ```
    pub fn new_with_constructor(constructor: C) -> Self {
        Self {
            metrics: Arc::new(RwLock::new(IndexMap::with_hasher(RandomState::new()))),
            constructor,
        }
    }
}

impl<S, M> Default for Family<S, M>
where
    M: Default,
{
    fn default() -> Self {
        Self::new_with_constructor(M::default)
    }
}

impl<S, M, C> Family<S, M, C>
where
    S: Eq + Hash,
    C: MetricConstructor<M>,
{
    /// Returns the metric for `label_set`, creating it when absent.
    ///
    /// The returned guard keeps the family read-locked. Holding it while
    /// accessing another label set in the same family can deadlock if that
    /// second label set needs to be created.
    pub fn get_or_create(&self, label_set: &S) -> FamilyMetricGuard<'_, M>
    where
        S: Clone,
    {
        self.get_or_create_with(label_set, || label_set.clone())
    }

    /// Returns the metric for `label_set`, creating it with `to_owned()` when
    /// absent.
    ///
    /// When the entry already exists, `label_set` is looked up without cloning
    /// or calling `to_owned`.
    ///
    /// The returned guard keeps the family read-locked. Holding it while
    /// accessing another label set in the same family can deadlock if that
    /// second label set needs to be created.
    ///
    /// # Panics
    ///
    /// Panics if `to_owned()` produces a key that is not [`Equivalent`] to
    /// `label_set`, or if its [`Hash`] disagrees with [`Equivalent`].
    pub fn get_or_create_with<Q>(
        &self,
        label_set: &Q,
        to_owned: impl FnOnce() -> S,
    ) -> FamilyMetricGuard<'_, M>
    where
        Q: Hash + Equivalent<S> + ?Sized,
    {
        match self.try_get_or_create_with(label_set, || Ok::<_, Infallible>(to_owned())) {
            Ok(guard) => guard,
            Err(never) => match never {},
        }
    }

    /// Returns the metric for `label_set`, creating it with fallible
    /// `to_owned()` when absent.
    ///
    /// When the entry already exists, `label_set` is looked up without cloning
    /// or calling `to_owned`. If `to_owned()` returns `Err`, the family is left
    /// unchanged and no metric is constructed.
    ///
    /// The returned guard keeps the family read-locked. Holding it while
    /// accessing another label set in the same family can deadlock if that
    /// second label set needs to be created.
    ///
    /// # Errors
    ///
    /// Returns the error produced by `to_owned()` when `label_set` is absent
    /// and key conversion fails.
    ///
    /// # Panics
    ///
    /// Panics if `to_owned()` returns `Ok(owned)` where `owned` is not
    /// [`Equivalent`] to `label_set`, or if its [`Hash`] disagrees with
    /// [`Equivalent`].
    pub fn try_get_or_create_with<Q, E>(
        &self,
        label_set: &Q,
        to_owned: impl FnOnce() -> Result<S, E>,
    ) -> Result<FamilyMetricGuard<'_, M>, E>
    where
        Q: Hash + Equivalent<S> + ?Sized,
    {
        if let Ok(metric) =
            RwLockReadGuard::try_map(self.metrics.read(), |metrics| metrics.get(label_set))
        {
            return Ok(FamilyMetricGuard::new(metric));
        }

        let mut metrics = self.metrics.write();
        if !metrics.contains_key(label_set) {
            let owned = to_owned()?;
            assert!(
                label_set.equivalent(&owned),
                "get_or_create_with: to_owned() must produce a key equivalent to label_set"
            );
            assert_eq!(
                metrics.hasher().hash_one(label_set),
                metrics.hasher().hash_one(&owned),
                "get_or_create_with: key Hash must match Equivalent"
            );
            assert!(
                !metrics.contains_key(&owned),
                "get_or_create_with: key Equivalent must be consistent with Eq"
            );
            metrics.insert(owned, self.constructor.new_metric());
        }

        let metrics = RwLockWriteGuard::downgrade(metrics);
        Ok(FamilyMetricGuard::new(RwLockReadGuard::map(
            metrics,
            |metrics| {
                metrics
                    .get(label_set)
                    .expect("metric exists after it was inserted (key Hash must match Equivalent)")
            },
        )))
    }

    /// Returns an owned handle to the metric for `label_set`, creating it when
    /// absent.
    ///
    /// The returned handle is a cheap clone that shares storage with the metric
    /// in the family, so updates through it are reflected in collection. Unlike
    /// [`get_or_create`](Self::get_or_create), it does not keep the family
    /// locked, so it is safe to hold and reuse (and avoids that method's
    /// deadlock hazard).
    ///
    /// For a stable label set, prefer resolving the handle once and reusing it
    /// rather than calling the family on every update.
    ///
    /// ```
    /// use foundations_metrics::{Counter, Family};
    /// use serde::Serialize;
    ///
    /// #[derive(Clone, Eq, Hash, PartialEq, Serialize)]
    /// struct Labels {
    ///     method: &'static str,
    /// }
    ///
    /// let requests = Family::<Labels, Counter>::default();
    ///
    /// // Resolve the handle once, then reuse it on the hot path.
    /// let gets = requests.get_or_create_owned(&Labels { method: "GET" });
    /// gets.inc();
    /// gets.inc();
    /// assert_eq!(gets.get(), 2);
    /// ```
    pub fn get_or_create_owned(&self, label_set: &S) -> M
    where
        S: Clone,
        M: Clone,
    {
        M::clone(&self.get_or_create(label_set))
    }

    /// Returns an owned handle to the metric for `label_set`, creating it with
    /// `to_owned()` when absent.
    ///
    /// Like [`get_or_create_owned`](Self::get_or_create_owned), the returned
    /// handle does not hold the family read lock.
    ///
    /// # Panics
    ///
    /// Panics if `to_owned()` produces a key that is not [`Equivalent`] to
    /// `label_set`, or if its [`Hash`] disagrees with [`Equivalent`].
    pub fn get_or_create_owned_with<Q>(&self, label_set: &Q, to_owned: impl FnOnce() -> S) -> M
    where
        Q: Hash + Equivalent<S> + ?Sized,
        M: Clone,
    {
        M::clone(&self.get_or_create_with(label_set, to_owned))
    }

    /// Returns an owned handle to the metric for `label_set`, creating it with
    /// fallible `to_owned()` when absent.
    ///
    /// Like [`get_or_create_owned`](Self::get_or_create_owned), the returned
    /// handle does not hold the family read lock.
    ///
    /// # Errors
    ///
    /// Returns the error produced by `to_owned()` when `label_set` is absent
    /// and key conversion fails.
    ///
    /// # Panics
    ///
    /// Panics if `to_owned()` returns `Ok(owned)` where `owned` is not
    /// [`Equivalent`] to `label_set`, or if its [`Hash`] disagrees with
    /// [`Equivalent`].
    pub fn try_get_or_create_owned_with<Q, E>(
        &self,
        label_set: &Q,
        to_owned: impl FnOnce() -> Result<S, E>,
    ) -> Result<M, E>
    where
        Q: Hash + Equivalent<S> + ?Sized,
        M: Clone,
    {
        self.try_get_or_create_with(label_set, to_owned)
            .map(|guard| M::clone(&guard))
    }

    /// Removes a label set, returning whether it was present.
    pub fn remove(&self, label_set: &S) -> bool {
        self.metrics.write().swap_remove(label_set).is_some()
    }

    /// Removes every label set from this family.
    pub fn clear(&self) {
        self.metrics.write().clear();
    }
}

impl<S, M, C> Clone for Family<S, M, C>
where
    C: Clone,
{
    fn clone(&self) -> Self {
        Self {
            metrics: Arc::clone(&self.metrics),
            constructor: self.constructor.clone(),
        }
    }
}

impl<S, M, C> fmt::Debug for Family<S, M, C>
where
    S: fmt::Debug,
    M: fmt::Debug,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Family")
            .field("metrics", &self.metrics)
            .finish_non_exhaustive()
    }
}

pub(super) struct FamilyEncodeErrors {
    first_label_error: Option<LabelError>,
    label_error_count: usize,
    first_metadata_error: Option<Option<String>>,
    metadata_error_count: usize,
}

impl FamilyEncodeErrors {
    pub(super) fn report(self) {
        if let Some(error) = self.first_label_error {
            report_collect_error(format_args!(
                "non-fatal error while collecting metrics: skipped {} label set(s); first serialization error: {error}",
                self.label_error_count
            ));
        }

        if let Some(name) = self.first_metadata_error {
            report_collect_error(format_args!(
                "non-fatal error while collecting metrics: skipped {} metric group(s) with inconsistent metadata; first relative name: {name:?}",
                self.metadata_error_count
            ));
        }
    }
}

pub(super) fn encode_family_entries<'a, S: Serialize + 'a, M: EncodeMetricValue + 'a>(
    metric_count: usize,
    entries: impl Iterator<Item = (&'a S, &'a M)>,
) -> (Vec<MetricFamily>, FamilyEncodeErrors) {
    let mut grouped: Vec<MetricFamily> = Vec::new();
    let mut first_label_error = None;
    let mut label_error_count = 0;
    let mut first_metadata_error = None;
    let mut metadata_error_count = 0;

    for (label_set, metric) in entries {
        let mut labels = match to_label_pairs(label_set) {
            Ok(labels) => labels,
            Err(error) => {
                label_error_count += 1;
                first_label_error.get_or_insert(error);
                continue;
            }
        };

        let encoded = metric.encode_metric_value();
        let mut remaining_rows: usize = encoded
            .iter()
            .filter(|family| !family.metric.is_empty())
            .map(|family| family.metric.len())
            .sum();

        for mut family in encoded {
            if family.metric.is_empty() {
                continue;
            }

            for row in &mut family.metric {
                remaining_rows -= 1;

                // Prepend so family labels stay before any metric-specific
                // labels (e.g. a histogram's `le`). Move into the final
                // consumer; clone for the rest.
                if remaining_rows == 0 {
                    row.label.splice(0..0, labels.drain(..));
                } else {
                    row.label.splice(0..0, labels.iter().cloned());
                }
            }

            if let Some(existing) = grouped
                .iter_mut()
                .find(|existing| existing.name == family.name)
            {
                if existing.help != family.help
                    || existing.r#type != family.r#type
                    || existing.unit != family.unit
                {
                    metadata_error_count += 1;
                    first_metadata_error.get_or_insert_with(|| family.name.clone());
                    continue;
                }

                existing.metric.append(&mut family.metric);
            } else {
                family
                    .metric
                    .reserve(metric_count.saturating_sub(family.metric.len()));
                grouped.push(family);
            }
        }
    }

    let errors = FamilyEncodeErrors {
        first_label_error,
        label_error_count,
        first_metadata_error,
        metadata_error_count,
    };
    (grouped, errors)
}

impl<S, M, C> EncodeMetricValue for Family<S, M, C>
where
    S: Serialize + Send + Sync + 'static,
    M: EncodeMetricValue,
    C: Send + Sync + 'static,
{
    fn encode_metric_value(&self) -> Vec<MetricFamily> {
        let metrics = self.metrics.read();
        // Each label set contributes one row per group, so a freshly created
        // group will grow to roughly this many rows.
        let (grouped, errors) = encode_family_entries(metrics.len(), metrics.iter());
        drop(metrics);
        errors.report();
        grouped
    }
}

#[cfg(test)]
mod tests {
    use std::hash::Hasher;

    use foundations_metrics_registry::proto::MetricType;
    use serde::Serialize;

    use super::*;
    use crate::{Counter, RangeGauge};

    #[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
    struct Labels {
        method: &'static str,
        status: u16,
    }

    #[test]
    fn creates_reuses_removes_and_clears_metrics() {
        let family = Family::<Labels, Counter>::default();
        let get = Labels {
            method: "GET",
            status: 200,
        };
        let post = Labels {
            method: "POST",
            status: 201,
        };

        family.get_or_create(&get).inc();
        family.get_or_create(&get).inc_by(2);
        family.get_or_create(&post).inc_by(4);

        assert_eq!(family.get_or_create(&get).get(), 3);
        assert_eq!(family.get_or_create(&post).get(), 4);
        assert!(family.remove(&post));
        assert!(!family.remove(&post));
        assert_eq!(family.get_or_create(&post).get(), 0);

        family.clear();
        assert_eq!(family.get_or_create(&get).get(), 0);
    }

    #[test]
    fn clones_share_metrics() {
        let family = Family::<Labels, Counter>::default();
        let clone = family.clone();
        let labels = Labels {
            method: "GET",
            status: 200,
        };

        family.get_or_create(&labels).inc();
        clone.get_or_create(&labels).inc();

        assert_eq!(family.get_or_create(&labels).get(), 2);
    }

    #[test]
    fn custom_constructor_creates_metrics() {
        let family = Family::<Labels, Counter, _>::new_with_constructor(|| {
            let counter = Counter::default();
            counter.inc_by(10);
            counter
        });
        let labels = Labels {
            method: "GET",
            status: 200,
        };

        assert_eq!(family.get_or_create(&labels).get(), 10);
    }

    #[test]
    fn encodes_one_row_per_label_set() {
        let family = Family::<Labels, Counter>::default();
        family
            .get_or_create(&Labels {
                method: "GET",
                status: 200,
            })
            .inc_by(3);
        family
            .get_or_create(&Labels {
                method: "POST",
                status: 201,
            })
            .inc_by(5);

        let families = family.encode_metric_value();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].name.as_deref(), Some(""));
        assert_eq!(families[0].r#type, Some(MetricType::Counter as i32));
        assert_eq!(families[0].metric.len(), 2);

        for row in &families[0].metric {
            let method = row
                .label
                .iter()
                .find(|label| label.name.as_deref() == Some("method"))
                .and_then(|label| label.value.as_deref())
                .expect("row has a method label");
            let value = row
                .counter
                .as_ref()
                .and_then(|counter| counter.value)
                .expect("row has a counter value");

            match method {
                "GET" => assert_eq!(value, 3.0),
                "POST" => assert_eq!(value, 5.0),
                method => panic!("unexpected method {method}"),
            }
        }
    }

    #[test]
    fn groups_each_range_gauge_suffix() {
        let family = Family::<Labels, RangeGauge>::default();
        let first = Labels {
            method: "GET",
            status: 200,
        };
        let second = Labels {
            method: "POST",
            status: 201,
        };

        family.get_or_create(&first).inc_by(3);
        family.get_or_create(&first).dec_by(2);
        family.get_or_create(&second).inc_by(5);

        let families = family.encode_metric_value();
        assert_eq!(families.len(), 3);

        for (family, suffix) in families.iter().zip(["", "_min", "_max"]) {
            assert_eq!(family.name.as_deref(), Some(suffix));
            assert_eq!(family.r#type, Some(MetricType::Gauge as i32));
            assert_eq!(family.metric.len(), 2);
            assert!(family.metric.iter().all(|row| row.label.len() == 2));
        }
    }

    #[test]
    fn skips_only_label_sets_that_fail_to_serialize() {
        #[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
        enum FallibleValue {
            Valid,
            Invalid(Vec<u8>),
        }

        #[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
        struct FallibleLabels {
            value: FallibleValue,
        }

        let family = Family::<FallibleLabels, Counter>::default();
        family
            .get_or_create(&FallibleLabels {
                value: FallibleValue::Valid,
            })
            .inc_by(3);
        family
            .get_or_create(&FallibleLabels {
                value: FallibleValue::Invalid(vec![1, 2, 3]),
            })
            .inc_by(5);

        let families = family.encode_metric_value();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].metric.len(), 1);
        assert_eq!(
            families[0].metric[0].label[0].value.as_deref(),
            Some("Valid")
        );
        assert_eq!(
            families[0].metric[0]
                .counter
                .as_ref()
                .and_then(|counter| counter.value),
            Some(3.0)
        );
    }

    #[test]
    fn skips_metric_groups_with_inconsistent_metadata() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MetadataMetric {
            unit: &'static str,
        }

        impl EncodeMetricValue for MetadataMetric {
            fn encode_metric_value(&self) -> Vec<MetricFamily> {
                let counter: Counter = Counter::default();
                let mut families = counter.encode_metric_value();
                families[0].unit = Some(self.unit.to_owned());
                families
            }
        }

        let metric_count = Arc::new(AtomicUsize::new(0));
        let family = Family::<Labels, MetadataMetric, _>::new_with_constructor({
            let metric_count = Arc::clone(&metric_count);
            move || MetadataMetric {
                unit: if metric_count.fetch_add(1, Ordering::Relaxed) == 0 {
                    "seconds"
                } else {
                    "bytes"
                },
            }
        });

        drop(family.get_or_create(&Labels {
            method: "GET",
            status: 200,
        }));
        drop(family.get_or_create(&Labels {
            method: "POST",
            status: 201,
        }));

        let families = family.encode_metric_value();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].metric.len(), 1);
    }

    #[test]
    fn empty_family_encodes_nothing() {
        let family = Family::<Labels, Counter>::default();
        assert!(family.encode_metric_value().is_empty());
    }

    #[test]
    fn get_or_create_with_skips_to_owned_on_cache_hit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let family = Family::<String, Counter>::default();
        let calls = AtomicUsize::new(0);

        family
            .get_or_create_with("GET", || {
                calls.fetch_add(1, Ordering::Relaxed);
                "GET".to_owned()
            })
            .inc();

        family
            .get_or_create_with("GET", || {
                calls.fetch_add(1, Ordering::Relaxed);
                panic!("to_owned must not be called on cache hit");
            })
            .inc_by(2);

        let owned = family.get_or_create_owned_with("GET", || {
            calls.fetch_add(1, Ordering::Relaxed);
            panic!("to_owned must not be called on cache hit");
        });
        owned.inc();

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(owned.get(), 4);
    }

    #[test]
    fn get_or_create_with_supports_custom_equivalent_borrowed_labels() {
        use std::hash::Hasher;

        #[derive(Eq, PartialEq)]
        struct OwnedLabels(Box<[Box<str>]>);

        impl Hash for OwnedLabels {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.0.len().hash(state);
                for item in &self.0 {
                    item.as_ref().hash(state);
                }
            }
        }

        struct BorrowedLabels<'a>(&'a [&'a str]);

        impl Hash for BorrowedLabels<'_> {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.0.len().hash(state);
                for &item in self.0 {
                    item.hash(state);
                }
            }
        }

        impl Equivalent<OwnedLabels> for BorrowedLabels<'_> {
            fn equivalent(&self, key: &OwnedLabels) -> bool {
                self.0.len() == key.0.len()
                    && self
                        .0
                        .iter()
                        .zip(key.0.iter())
                        .all(|(a, b)| *a == b.as_ref())
            }
        }

        let family = Family::<OwnedLabels, Counter>::default();
        let borrowed = BorrowedLabels(&["api", "200"]);

        family
            .get_or_create_with(&borrowed, || {
                OwnedLabels(borrowed.0.iter().map(|&s| Box::from(s)).collect())
            })
            .inc();

        family
            .get_or_create_with(&borrowed, || {
                panic!("to_owned must not be called on cache hit");
            })
            .inc_by(4);

        assert_eq!(
            family
                .get_or_create_owned_with(&borrowed, || unreachable!())
                .get(),
            5
        );
    }

    #[test]
    #[should_panic(expected = "equivalent")]
    fn get_or_create_with_panics_when_to_owned_is_not_equivalent() {
        let family = Family::<String, Counter>::default();
        let _ = family.get_or_create_with("expected", || "wrong".to_owned());
    }

    #[test]
    fn get_or_create_with_panics_on_mismatched_hash_without_clobbering_existing() {
        #[derive(Clone, Eq, PartialEq)]
        struct OwnedKey(&'static str);

        impl Hash for OwnedKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.0.hash(state);
            }
        }

        struct BadBorrowed(&'static str);

        impl Hash for BadBorrowed {
            fn hash<H: Hasher>(&self, state: &mut H) {
                12345_u64.hash(state);
            }
        }

        impl Equivalent<OwnedKey> for BadBorrowed {
            fn equivalent(&self, key: &OwnedKey) -> bool {
                self.0 == key.0
            }
        }

        let empty_family = Family::<OwnedKey, Counter>::default();
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = empty_family.get_or_create_with(&BadBorrowed("a"), || OwnedKey("a"));
        }));
        assert!(err.is_err());
        assert!(!empty_family.remove(&OwnedKey("a")));

        let family = Family::<OwnedKey, Counter>::default();
        family.get_or_create(&OwnedKey("a")).inc_by(5);
        family.get_or_create(&OwnedKey("b")).inc_by(1);
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = family.get_or_create_with(&BadBorrowed("a"), || OwnedKey("a"));
        }));
        assert!(err.is_err());
        assert_eq!(family.get_or_create(&OwnedKey("a")).get(), 5);
        assert_eq!(family.get_or_create(&OwnedKey("b")).get(), 1);
    }

    #[test]
    fn guard_implements_as_ref() {
        fn inc_via_as_ref(counter: impl AsRef<Counter>) {
            counter.as_ref().inc();
        }

        let family = Family::<String, Counter>::default();
        let guard = family.get_or_create_with("ok", || "ok".to_owned());
        inc_via_as_ref(&guard);
        inc_via_as_ref(guard);
        assert_eq!(family.get_or_create(&"ok".to_owned()).get(), 2);
    }

    #[test]
    fn try_get_or_create_with_propagates_err_and_skips_closure_on_hit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let constructed = Arc::new(AtomicUsize::new(0));
        let family = Family::<String, Counter, _>::new_with_constructor({
            let constructed = Arc::clone(&constructed);
            move || {
                constructed.fetch_add(1, Ordering::Relaxed);
                Counter::default()
            }
        });

        let err = family.try_get_or_create_with("bad", || Err::<String, _>("rejected"));
        assert_eq!(err.unwrap_err(), "rejected");
        assert_eq!(constructed.load(Ordering::Relaxed), 0);
        assert!(!family.remove(&"bad".to_owned()));

        family
            .try_get_or_create_with("ok", || Ok::<_, &str>("ok".to_owned()))
            .unwrap()
            .inc();
        assert_eq!(constructed.load(Ordering::Relaxed), 1);

        // Cache hit must not invoke `to_owned`, even if it would fail.
        family
            .try_get_or_create_with("ok", || Err::<String, _>("must not run"))
            .unwrap()
            .inc();
        let owned = family
            .try_get_or_create_owned_with("ok", || Err::<String, _>("must not run"))
            .unwrap();
        owned.inc();
        assert_eq!(family.get_or_create(&"ok".to_owned()).get(), 3);

        let owned_err =
            family.try_get_or_create_owned_with("missing", || Err::<String, _>("limit"));
        assert_eq!(owned_err.unwrap_err(), "limit");
        assert_eq!(constructed.load(Ordering::Relaxed), 1);
    }
}
