use std::convert::Infallible;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::{Arc, MutexGuard as StdMutexGuard};

use arc_swap::{ArcSwap, Guard};
use equivalent::Equivalent;
use indexmap::IndexMap;
use parking_lot::Mutex;
use rustc_hash::FxBuildHasher;
use serde::Serialize;

use super::family::{MetricConstructor, encode_family_entries};
use crate::{MetricFamily, value::EncodeMetricValue};

type Table<S, M> = IndexMap<Arc<S>, Arc<M>, FxBuildHasher>;

fn empty_table<S, M>() -> Table<S, M> {
    IndexMap::with_hasher(FxBuildHasher)
}

struct QueryRef<'a, Q: ?Sized>(&'a Q);

impl<Q: Hash + ?Sized> Hash for QueryRef<'_, Q> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<S, Q> Equivalent<Arc<S>> for QueryRef<'_, Q>
where
    Q: Equivalent<S> + ?Sized,
{
    #[inline]
    fn equivalent(&self, key: &Arc<S>) -> bool {
        self.0.equivalent(key.as_ref())
    }
}

struct ReadMostlyFamilyInner<S, M> {
    table: ArcSwap<Table<S, M>>,
    write_lock: Mutex<()>,
}

/// A wait-free read-mostly set of metrics differentiated by label values.
///
/// Compared to [`Family`](super::Family), lookups for existing label sets
/// perform no locking and no shared reference-count writes: they read an
/// [`ArcSwap`] snapshot of an open-addressed table keyed with `FxBuildHasher`,
/// making reads wait-free and scaling linearly across cores.
///
/// Writes ([`get_or_create`](Self::get_or_create) on cache miss,
/// [`remove`](Self::remove), and [`clear`](Self::clear)) serialize under a
/// mutex and copy-on-write the lookup table while sharing existing label keys
/// and metrics via [`Arc`]. Prefer [`Family`](super::Family) when label sets
/// are inserted or removed frequently.
///
/// # Security
///
/// `FxBuildHasher` is deterministic and not HashDoS-resistant, so
/// `ReadMostlyFamily` should only be used with trusted, bounded label sets.
/// Callers with untrusted or attacker-influenced label values should use
/// [`Family`](super::Family), which uses [`std::hash::RandomState`].
///
/// # Examples
///
/// ```
/// use foundations_metrics::{Counter, ReadMostlyFamily};
///
/// let requests = ReadMostlyFamily::<String, Counter>::default();
/// requests
///     .get_or_create_with("GET", || "GET".to_owned())
///     .inc();
/// assert_eq!(requests.get("GET").unwrap().get(), 1);
/// ```
pub struct ReadMostlyFamily<S, M, C = fn() -> M> {
    inner: Arc<ReadMostlyFamilyInner<S, M>>,
    constructor: C,
}

/// Short-lived access to a metric stored in a [`ReadMostlyFamily`].
///
/// Pins the current table snapshot via an [`arc_swap::Guard`] without
/// incrementing any shared [`Arc`] reference counts or holding a lock. For
/// long-lived reuse across many operations, prefer
/// [`ReadMostlyFamily::get_or_create_owned`] or
/// [`ReadMostlyFamily::get_or_create_owned_with`].
/// Holding a guard pins the entire table snapshot in memory across concurrent
/// updates or removals and occupies one of `arc_swap`'s bounded per-thread fast
/// slots. Like [`FamilyMetricGuard`](super::FamilyMetricGuard), this guard is
/// `!Send` so it cannot accidentally be held across `.await` points in `Send`
/// tasks or moved across threads:
///
/// ```compile_fail
/// use foundations_metrics::{Counter, ReadMostlyFamilyGuard};
///
/// fn assert_send<T: Send>() {}
/// assert_send::<ReadMostlyFamilyGuard<String, Counter>>();
/// ```
#[must_use = "if unused the family guard is immediately dropped"]
pub struct ReadMostlyFamilyGuard<S, M> {
    table: Guard<Arc<Table<S, M>>>,
    index: usize,
    _not_send: PhantomData<StdMutexGuard<'static, ()>>,
}

impl<S, M> ReadMostlyFamilyGuard<S, M> {
    #[inline]
    fn new(table: Guard<Arc<Table<S, M>>>, index: usize) -> Self {
        Self {
            table,
            index,
            _not_send: PhantomData,
        }
    }
}

impl<S, M> Deref for ReadMostlyFamilyGuard<S, M> {
    type Target = M;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.table[self.index]
    }
}

impl<S, M> AsRef<M> for ReadMostlyFamilyGuard<S, M> {
    #[inline]
    fn as_ref(&self) -> &M {
        self
    }
}
impl<S, M: fmt::Debug> fmt::Debug for ReadMostlyFamilyGuard<S, M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

impl<S, M: fmt::Display> fmt::Display for ReadMostlyFamilyGuard<S, M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, formatter)
    }
}

impl<S, M, C> ReadMostlyFamily<S, M, C> {
    /// Creates an empty read-mostly family that uses `constructor` for new
    /// label sets.
    pub fn new_with_constructor(constructor: C) -> Self {
        Self {
            inner: Arc::new(ReadMostlyFamilyInner {
                table: ArcSwap::from_pointee(empty_table()),
                write_lock: Mutex::new(()),
            }),
            constructor,
        }
    }
}

impl<S, M> Default for ReadMostlyFamily<S, M>
where
    M: Default,
{
    fn default() -> Self {
        Self::new_with_constructor(M::default)
    }
}

impl<S, M, C> ReadMostlyFamily<S, M, C>
where
    S: Eq + Hash,
{
    /// Returns a guard for `label_set` if it is already present, without
    /// locking or allocating.
    #[inline]
    pub fn get<Q>(&self, label_set: &Q) -> Option<ReadMostlyFamilyGuard<S, M>>
    where
        Q: Hash + Equivalent<S> + ?Sized,
    {
        let table = self.inner.table.load();
        let index = table.get_index_of(&QueryRef(label_set))?;
        Some(ReadMostlyFamilyGuard::new(table, index))
    }

    /// Removes a label set, returning whether it was present.
    ///
    /// Existing [`ReadMostlyFamilyGuard`]s remain valid and continue reading
    /// from the snapshot they pinned without deadlocking.
    pub fn remove<Q>(&self, label_set: &Q) -> bool
    where
        Q: Hash + Equivalent<S> + ?Sized,
    {
        let _write_guard = self.inner.write_lock.lock();
        let current = self.inner.table.load();
        let Some(index) = current.get_index_of(&QueryRef(label_set)) else {
            return false;
        };

        let mut next = Table::clone(&current);
        drop(current);

        let removed = next.swap_remove_index(index);
        debug_assert!(removed.is_some());

        let old = self.inner.table.swap(Arc::new(next));
        drop(_write_guard);
        drop(removed);
        drop(old);
        true
    }

    /// Removes every label set from this family.
    ///
    /// Existing [`ReadMostlyFamilyGuard`]s remain valid and continue reading
    /// from the snapshot they pinned without deadlocking.
    pub fn clear(&self) {
        let _write_guard = self.inner.write_lock.lock();
        if self.inner.table.load().is_empty() {
            return;
        }
        let old = self.inner.table.swap(Arc::new(empty_table()));
        drop(_write_guard);
        drop(old);
    }
}

impl<S, M, C> ReadMostlyFamily<S, M, C>
where
    S: Eq + Hash,
    C: MetricConstructor<M>,
{
    /// Returns the metric for `label_set`, creating it when absent.
    ///
    /// On cache hits, this performs a wait-free lookup without locking or
    /// cloning `label_set`.
    #[inline]
    pub fn get_or_create(&self, label_set: &S) -> ReadMostlyFamilyGuard<S, M>
    where
        S: Clone,
    {
        self.get_or_create_with(label_set, || label_set.clone())
    }

    /// Returns the metric for `label_set`, creating it with `to_owned()` when
    /// absent.
    ///
    /// On cache hits, this performs a wait-free lookup without locking,
    /// allocating, or calling `to_owned`.
    ///
    /// # Panics
    ///
    /// Panics if `to_owned()` produces a key that is not [`Equivalent`] to
    /// `label_set`, or if its [`Hash`] disagrees with [`Equivalent`].
    #[inline]
    pub fn get_or_create_with<Q>(
        &self,
        label_set: &Q,
        to_owned: impl FnOnce() -> S,
    ) -> ReadMostlyFamilyGuard<S, M>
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
    /// On cache hits, this performs a wait-free lookup without locking,
    /// allocating, or calling `to_owned`. If `to_owned()` returns `Err`, the
    /// family is left unchanged and no metric is constructed.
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
    #[inline]
    pub fn try_get_or_create_with<Q, E>(
        &self,
        label_set: &Q,
        to_owned: impl FnOnce() -> Result<S, E>,
    ) -> Result<ReadMostlyFamilyGuard<S, M>, E>
    where
        Q: Hash + Equivalent<S> + ?Sized,
    {
        let table = self.inner.table.load();
        if let Some(index) = table.get_index_of(&QueryRef(label_set)) {
            return Ok(ReadMostlyFamilyGuard::new(table, index));
        }
        drop(table);

        self.try_get_or_create_slow(label_set, to_owned)
    }

    #[cold]
    fn try_get_or_create_slow<Q, E>(
        &self,
        label_set: &Q,
        to_owned: impl FnOnce() -> Result<S, E>,
    ) -> Result<ReadMostlyFamilyGuard<S, M>, E>
    where
        Q: Hash + Equivalent<S> + ?Sized,
    {
        let _write_guard = self.inner.write_lock.lock();
        let current = self.inner.table.load();
        if let Some(index) = current.get_index_of(&QueryRef(label_set)) {
            return Ok(ReadMostlyFamilyGuard::new(current, index));
        }

        let owned = to_owned()?;
        assert!(
            label_set.equivalent(&owned),
            "get_or_create_with: to_owned() must produce a key equivalent to label_set"
        );
        assert_eq!(
            current.hasher().hash_one(QueryRef(label_set)),
            current.hasher().hash_one(&owned),
            "get_or_create_with: key Hash must match Equivalent"
        );
        assert!(
            current.get_index_of(&QueryRef(&owned)).is_none(),
            "get_or_create_with: key Equivalent must be consistent with Eq"
        );
        let key = Arc::new(owned);
        let metric = Arc::new(self.constructor.new_metric());

        let mut next = Table::clone(&current);
        drop(current);

        let (index, replaced) = next.insert_full(key, metric);
        debug_assert!(replaced.is_none());

        let next = Arc::new(next);
        let next_ptr = Arc::as_ptr(&next);
        let old = self.inner.table.swap(next);

        // Load while `_write_guard` is still held so a concurrent `remove()` or
        // `clear()` cannot swap out `next` before our guard pins it.
        let table = self.inner.table.load();
        debug_assert_eq!(Arc::as_ptr(&table), next_ptr);
        debug_assert!(
            table
                .get_index(index)
                .is_some_and(|(stored, _)| label_set.equivalent(stored.as_ref()))
        );

        drop(_write_guard);
        drop(old);

        Ok(ReadMostlyFamilyGuard::new(table, index))
    }

    /// Returns an owned handle to the metric for `label_set`, creating it when
    /// absent.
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
}

impl<S, M, C> Clone for ReadMostlyFamily<S, M, C>
where
    C: Clone,
{
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            constructor: self.constructor.clone(),
        }
    }
}

impl<S, M, C> fmt::Debug for ReadMostlyFamily<S, M, C>
where
    S: fmt::Debug,
    M: fmt::Debug,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let table = self.inner.table.load_full();
        formatter
            .debug_struct("ReadMostlyFamily")
            .field("entries", &*table)
            .finish_non_exhaustive()
    }
}

impl<S, M, C> EncodeMetricValue for ReadMostlyFamily<S, M, C>
where
    S: Serialize + Send + Sync + 'static,
    M: EncodeMetricValue,
    C: Send + Sync + 'static,
{
    fn encode_metric_value(&self) -> Vec<MetricFamily> {
        let table = self.inner.table.load_full();
        let (grouped, errors) = encode_family_entries(
            table.len(),
            table
                .iter()
                .map(|(label_set, metric)| (label_set.as_ref(), metric.as_ref())),
        );
        drop(table);
        errors.report();
        grouped
    }
}

#[cfg(test)]
mod tests {
    use std::hash::Hasher;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use foundations_metrics_registry::proto::MetricType;
    use serde::ser::Error as _;

    use super::*;
    use crate::{Counter, EncodeMetric, Histogram, HistogramBuilder, NamedMetric};

    #[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
    struct Labels {
        method: &'static str,
        status: u16,
    }

    #[test]
    fn get_get_or_create_remove_clear_and_clones() {
        let family = ReadMostlyFamily::<Labels, Counter>::default();
        let clone = family.clone();

        let get_200 = Labels {
            method: "GET",
            status: 200,
        };
        let post_201 = Labels {
            method: "POST",
            status: 201,
        };
        let put_204 = Labels {
            method: "PUT",
            status: 204,
        };

        assert!(family.get(&get_200).is_none());

        family.get_or_create(&get_200).inc();
        clone.get_or_create(&post_201).inc_by(2);
        family.get_or_create(&put_204).inc_by(3);
        assert_eq!(family.get(&get_200).unwrap().get(), 1);

        let owned = clone.get_or_create_owned(&get_200);
        owned.inc();
        assert_eq!(family.get(&get_200).unwrap().get(), 2);

        // Removing a non-last entry exercises swap_remove index fixup for `put_204`.
        assert!(family.remove(&get_200));
        assert!(!family.remove(&get_200));
        assert!(family.get(&get_200).is_none());
        assert_eq!(family.get(&post_201).unwrap().get(), 2);
        assert_eq!(family.get(&put_204).unwrap().get(), 3);

        assert!(family.remove(&put_204));
        assert_eq!(family.get(&post_201).unwrap().get(), 2);

        family.clear();
        assert!(family.get(&post_201).is_none());
        assert!(family.encode_metric_value().is_empty());
    }

    #[test]
    fn get_or_create_with_skips_to_owned_on_cache_hit_and_supports_custom_equivalent() {
        #[derive(Eq, PartialEq, Serialize)]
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

        let family = ReadMostlyFamily::<OwnedLabels, Counter>::default();
        let calls = AtomicUsize::new(0);
        let borrowed = BorrowedLabels(&["GET", "200"]);

        family
            .get_or_create_with(&borrowed, || {
                calls.fetch_add(1, Ordering::Relaxed);
                OwnedLabels(borrowed.0.iter().map(|&s| Box::from(s)).collect())
            })
            .inc();

        family
            .get_or_create_with(&borrowed, || {
                calls.fetch_add(1, Ordering::Relaxed);
                panic!("to_owned must not be called on cache hit");
            })
            .inc_by(2);

        let owned = family.get_or_create_owned_with(&borrowed, || {
            calls.fetch_add(1, Ordering::Relaxed);
            panic!("to_owned must not be called on cache hit");
        });
        owned.inc();

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(family.get(&borrowed).unwrap().get(), 4);
        assert!(family.remove(&borrowed));
        assert!(family.get(&borrowed).is_none());
    }

    #[test]
    #[should_panic(expected = "equivalent")]
    fn get_or_create_with_panics_when_to_owned_is_not_equivalent() {
        let family = ReadMostlyFamily::<String, Counter>::default();
        let _ = family.get_or_create_with("expected", || "wrong".to_owned());
    }

    #[test]
    fn guard_remains_valid_across_remove_and_clear_without_deadlock() {
        let family = ReadMostlyFamily::<String, Counter>::default();
        family
            .get_or_create_with("route_a", || "route_a".to_owned())
            .inc_by(7);

        let guard = family.get("route_a").unwrap();
        assert!(family.remove("route_a"));
        assert_eq!(guard.get(), 7);

        family
            .get_or_create_with("route_b", || "route_b".to_owned())
            .inc_by(3);
        family.clear();
        assert_eq!(guard.get(), 7);
    }

    #[test]
    fn concurrent_reads_inserts_removes_clears_and_encodes() {
        let family = ReadMostlyFamily::<String, Counter>::default();
        let stop = Arc::new(AtomicBool::new(false));
        let ops = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        std::thread::scope(|scope| {
            for tid in 0..4 {
                let family = family.clone();
                let stop = Arc::clone(&stop);
                let ops = Arc::clone(&ops);
                scope.spawn(move || {
                    let mut step = 0_usize;
                    while !stop.load(Ordering::Relaxed) {
                        let key = format!("k_{}", (tid * 7 + step) % 16);
                        family
                            .get_or_create_with(key.as_str(), || key.clone())
                            .inc();
                        if let Some(guard) = family.get(key.as_str()) {
                            let _ = guard.get();
                        }
                        ops.fetch_add(1, Ordering::Relaxed);
                        step += 1;
                    }
                });
            }

            let mutator_family = family.clone();
            let mutator_stop = Arc::clone(&stop);
            let mutator_ops = Arc::clone(&ops);
            scope.spawn(move || {
                let mut step = 0_usize;
                while !mutator_stop.load(Ordering::Relaxed) {
                    let key = format!("k_{}", step % 16);
                    mutator_family.remove(key.as_str());
                    if step.is_multiple_of(50) {
                        mutator_family.clear();
                    }
                    mutator_ops.fetch_add(1, Ordering::Relaxed);
                    step += 1;
                }
            });

            while ops.load(Ordering::Relaxed) < 200 {
                let families = family.encode_metric_value();
                assert!(families.len() <= 1);
                std::thread::yield_now();
            }
            for _ in 0..50 {
                let families = family.encode_metric_value();
                assert!(families.len() <= 1);
                std::thread::yield_now();
            }

            stop.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn encodes_histograms_and_skips_label_serialization_errors() {
        let histograms =
            ReadMostlyFamily::<Labels, Histogram, HistogramBuilder>::new_with_constructor(
                HistogramBuilder {
                    buckets: &[0.1, 1.0],
                },
            );
        histograms
            .get_or_create(&Labels {
                method: "GET",
                status: 200,
            })
            .observe(0.5);
        let encoded = NamedMetric::new("http_duration", "Latency.", histograms).encode();
        assert_eq!(encoded[0].r#type, Some(MetricType::Histogram as i32));
        assert_eq!(encoded[0].metric[0].label.len(), 2);

        #[derive(Eq, Hash, PartialEq)]
        struct MaybeBrokenLabel {
            name: &'static str,
            fail: bool,
        }

        impl Serialize for MaybeBrokenLabel {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if self.fail {
                    return Err(S::Error::custom("broken label"));
                }
                #[derive(Serialize)]
                struct Inner {
                    name: &'static str,
                }
                Inner { name: self.name }.serialize(serializer)
            }
        }

        let counters = ReadMostlyFamily::<MaybeBrokenLabel, Counter>::default();
        counters
            .get_or_create_with(
                &MaybeBrokenLabel {
                    name: "ok",
                    fail: false,
                },
                || MaybeBrokenLabel {
                    name: "ok",
                    fail: false,
                },
            )
            .inc();
        counters
            .get_or_create_with(
                &MaybeBrokenLabel {
                    name: "bad",
                    fail: true,
                },
                || MaybeBrokenLabel {
                    name: "bad",
                    fail: true,
                },
            )
            .inc();
        let families = counters.encode_metric_value();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].metric.len(), 1);
        assert_eq!(families[0].metric[0].label[0].value.as_deref(), Some("ok"));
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

        let empty_family = ReadMostlyFamily::<OwnedKey, Counter>::default();
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = empty_family.get_or_create_with(&BadBorrowed("a"), || OwnedKey("a"));
        }));
        assert!(err.is_err());
        assert!(empty_family.get(&OwnedKey("a")).is_none());

        let family = ReadMostlyFamily::<OwnedKey, Counter>::default();
        family.get_or_create(&OwnedKey("a")).inc_by(5);
        family.get_or_create(&OwnedKey("b")).inc_by(1);
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = family.get_or_create_with(&BadBorrowed("a"), || OwnedKey("a"));
        }));
        assert!(err.is_err());
        assert_eq!(family.get(&OwnedKey("a")).unwrap().get(), 5);
        assert_eq!(family.get(&OwnedKey("b")).unwrap().get(), 1);
    }

    #[test]
    fn guard_implements_as_ref_and_sync() {
        fn assert_sync<T: Sync>() {}
        fn inc_via_as_ref(counter: impl AsRef<Counter>) {
            counter.as_ref().inc();
        }

        assert_sync::<ReadMostlyFamilyGuard<String, Counter>>();
        let family = ReadMostlyFamily::<String, Counter>::default();
        let guard = family.get_or_create_with("ok", || "ok".to_owned());
        inc_via_as_ref(&guard);
        inc_via_as_ref(guard);
        assert_eq!(family.get("ok").unwrap().get(), 2);
    }

    #[test]
    fn try_get_or_create_with_propagates_err_and_skips_closure_on_hit() {
        let constructed = Arc::new(AtomicUsize::new(0));
        let family = ReadMostlyFamily::<String, Counter, _>::new_with_constructor({
            let constructed = Arc::clone(&constructed);
            move || {
                constructed.fetch_add(1, Ordering::Relaxed);
                Counter::default()
            }
        });

        let err = family.try_get_or_create_with("bad", || Err::<String, _>("rejected"));
        assert_eq!(err.unwrap_err(), "rejected");
        assert_eq!(constructed.load(Ordering::Relaxed), 0);
        assert!(family.get("bad").is_none());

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
        assert_eq!(family.get("ok").unwrap().get(), 3);

        let owned_err =
            family.try_get_or_create_owned_with("missing", || Err::<String, _>("limit"));
        assert_eq!(owned_err.unwrap_err(), "limit");
        assert_eq!(constructed.load(Ordering::Relaxed), 1);
    }
}
