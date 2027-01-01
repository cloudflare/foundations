use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use foundations_metrics_registry::proto::{self, MetricType};
use serde::Serialize;

use super::IntoF64;
use super::exemplar::{
    Exemplar, StoredExemplar, WithExemplar, finish_exemplar, system_time_to_timestamp,
};

use crate::{MetricFamily, value::EncodeMetricValue};

/// A monotonically increasing value, such as a request count or bytes served.
///
/// A [`Counter`] may only ever be incremented; it never decreases (aside from a
/// reset to zero on process restart). It is a cheap handle over shared atomic
/// storage: [`Clone`] hands out another reference to the *same* series, so the
/// same counter can be incremented from many places and read back as a single
/// total.
///
/// # Examples
///
/// ```
/// use foundations_metrics::Counter;
///
/// let requests: Counter = Counter::default();
/// requests.inc();
/// requests.inc_by(4);
/// assert_eq!(requests.get(), 5);
///
/// // Clones share storage.
/// let alias = requests.clone();
/// alias.inc();
/// assert_eq!(requests.get(), 6);
/// ```
#[derive(Debug)]
pub struct Counter<N = u64, A = AtomicU64> {
    val: Arc<A>,
    marker: PhantomData<N>,
}

/// Atomic storage backing a [`Counter`].
///
/// Implemented for the numeric types a counter can hold. Foundations provides
/// implementations for `u64` and `f64` over [`AtomicU64`]; downstream code may
/// implement it for custom storage.
pub trait CounterAtomic<N> {
    /// Increments the value by one, returning the previous value.
    fn inc(&self) -> N;

    /// Increments the value by `v`, returning the previous value.
    fn inc_by(&self, v: N) -> N;

    /// Loads the current value.
    fn get(&self) -> N;
}

impl CounterAtomic<u64> for AtomicU64 {
    #[inline]
    fn inc(&self) -> u64 {
        self.inc_by(1)
    }

    #[inline]
    fn inc_by(&self, v: u64) -> u64 {
        self.fetch_add(v, Ordering::Relaxed)
    }

    #[inline]
    fn get(&self) -> u64 {
        self.load(Ordering::Relaxed)
    }
}

impl CounterAtomic<f64> for AtomicU64 {
    #[inline]
    fn inc(&self) -> f64 {
        self.inc_by(1.0)
    }

    #[inline]
    fn inc_by(&self, v: f64) -> f64 {
        super::update_f64(self, |old| old + v)
    }

    #[inline]
    fn get(&self) -> f64 {
        f64::from_bits(self.load(Ordering::Relaxed))
    }
}

impl<N, A: CounterAtomic<N>> Counter<N, A> {
    /// Increments the counter by one, returning the previous value.
    #[inline]
    pub fn inc(&self) -> N {
        self.val.inc()
    }

    /// Increments the counter by `v`, returning the previous value.
    #[inline]
    pub fn inc_by(&self, v: N) -> N {
        self.val.inc_by(v)
    }

    /// Returns the current value.
    #[inline]
    pub fn get(&self) -> N {
        self.val.get()
    }

    /// Returns a reference to the underlying atomic storage.
    #[inline]
    pub fn inner(&self) -> &A {
        self.val.as_ref()
    }
}

impl<N, A> Clone for Counter<N, A> {
    fn clone(&self) -> Self {
        Self {
            val: Arc::clone(&self.val),
            marker: PhantomData,
        }
    }
}

impl<N, A: Default> Default for Counter<N, A> {
    fn default() -> Self {
        Self {
            val: Arc::new(A::default()),
            marker: PhantomData,
        }
    }
}

/// Builds the protobuf `MetricFamily` for a counter value.
///
/// The name/help are left empty here; they are populated at registration and
/// encode time.
pub(super) fn encode_counter(value: f64) -> Vec<MetricFamily> {
    vec![MetricFamily {
        name: Some(String::new()),
        help: None,
        r#type: Some(MetricType::Counter as i32),
        metric: vec![proto::Metric {
            counter: Some(proto::Counter {
                value: Some(value),
                ..Default::default()
            }),
            ..Default::default()
        }],
        unit: None,
    }]
}

impl<N, A> EncodeMetricValue for Counter<N, A>
where
    N: IntoF64,
    A: CounterAtomic<N> + Send + Sync + 'static,
{
    fn encode_metric_value(&self) -> Vec<MetricFamily> {
        encode_counter(self.get().into_f64())
    }
}

macro_rules! impl_counter_with_exemplar {
    ($value:ty, $variant:ident) => {
        impl<S, A> WithExemplar<Counter<$value, A>, S>
        where
            A: CounterAtomic<$value>,
        {
            /// Increments the counter by `value`, records the exemplar, and
            /// returns the previous total.
            pub fn inc_by_with_exemplar(&self, label_set: S, value: $value) -> $value {
                self.inc_by_with_exemplar_at(label_set, value, None)
            }

            /// Increments the counter by `value`, records the exemplar with an
            /// optional timestamp, and returns the previous total. Timestamps
            /// before `UNIX_EPOCH` or outside protobuf's `Timestamp` range are
            /// omitted.
            pub fn inc_by_with_exemplar_at(
                &self,
                label_set: S,
                value: $value,
                timestamp: Option<SystemTime>,
            ) -> $value {
                let timestamp = timestamp.and_then(system_time_to_timestamp);
                let exemplar = StoredExemplar::$variant(Exemplar::new(label_set, value, timestamp));
                let mut exemplars = self.exemplars.lock();
                let previous = self.inner.inc_by(value);
                exemplars.record_single(exemplar, "counter");
                previous
            }
        }
    };
}

impl_counter_with_exemplar!(i64, I64);
impl_counter_with_exemplar!(u64, U64);
impl_counter_with_exemplar!(f64, F64);

impl<S, N, A> EncodeMetricValue for WithExemplar<Counter<N, A>, S>
where
    S: Serialize + Send + Sync + 'static,
    N: IntoF64,
    A: CounterAtomic<N> + Send + Sync + 'static,
{
    fn encode_metric_value(&self) -> Vec<MetricFamily> {
        let exemplars = self.exemplars.lock();
        let exemplar = exemplars.clone_single("counter");
        let value = self.inner.get().into_f64();
        drop(exemplars);

        let mut families = encode_counter(value);
        let counter = families[0].metric[0]
            .counter
            .as_mut()
            .expect("counter encoder always creates a counter value");
        counter.exemplar = finish_exemplar(exemplar.as_ref().map(StoredExemplar::encode));
        families
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded_value<N, A>(counter: Counter<N, A>) -> f64
    where
        N: IntoF64,
        A: CounterAtomic<N> + Send + Sync + 'static,
    {
        let families = counter.encode_metric_value();
        let family = &families[0];

        assert_eq!(family.r#type, Some(MetricType::Counter as i32));
        assert_eq!(family.metric.len(), 1);

        family.metric[0]
            .counter
            .as_ref()
            .and_then(|counter| counter.value)
            .expect("encoded counter has a value")
    }

    #[test]
    fn inc_inc_by_and_get() {
        let counter = Counter::<u64>::default();
        assert_eq!(counter.get(), 0);

        assert_eq!(counter.inc(), 0);
        assert_eq!(counter.get(), 1);

        assert_eq!(counter.inc_by(4), 1);
        assert_eq!(counter.get(), 5);
    }

    #[test]
    fn f64_counter_inc_and_get() {
        let counter = Counter::<f64>::default();
        assert_eq!(counter.get(), 0.0);

        assert_eq!(counter.inc(), 0.0);
        assert_eq!(counter.inc_by(1.5), 1.0);
        assert_eq!(counter.get(), 2.5);
    }

    #[test]
    fn clones_share_storage() {
        let counter: Counter = Counter::default();
        let alias = counter.clone();

        counter.inc();
        alias.inc();

        assert_eq!(counter.get(), 2);
        assert_eq!(alias.get(), 2);
    }

    #[test]
    fn encodes_counter_values() {
        let unsigned = Counter::<u64>::default();
        unsigned.inc_by(7);
        assert_eq!(encoded_value(unsigned), 7.0);

        let float = Counter::<f64>::default();
        float.inc_by(1.5);
        assert_eq!(encoded_value(float), 1.5);
    }

    #[test]
    fn inc_by_with_exemplar_at_records_optional_timestamp() {
        use std::time::{Duration, UNIX_EPOCH};

        #[derive(Clone, serde::Serialize)]
        struct TraceLabels {
            trace_id: &'static str,
        }

        let counter = WithExemplar::<Counter<u64>, TraceLabels>::default();
        assert_eq!(
            counter.inc_by_with_exemplar_at(
                TraceLabels { trace_id: "ts" },
                3,
                Some(UNIX_EPOCH + Duration::new(1_700_000_123, 45)),
            ),
            0
        );
        let families = counter.encode_metric_value();
        let exemplar = families[0].metric[0]
            .counter
            .as_ref()
            .unwrap()
            .exemplar
            .as_ref()
            .unwrap();
        assert_eq!(exemplar.value, Some(3.0));
        assert_eq!(exemplar.timestamp.unwrap().seconds, 1_700_000_123);
        assert_eq!(exemplar.timestamp.unwrap().nanos, 45);

        counter.inc_by_with_exemplar_at(
            TraceLabels { trace_id: "pre" },
            2,
            Some(UNIX_EPOCH - Duration::from_secs(1)),
        );
        let families = counter.encode_metric_value();
        let exemplar = families[0].metric[0]
            .counter
            .as_ref()
            .unwrap()
            .exemplar
            .as_ref()
            .unwrap();
        assert!(exemplar.timestamp.is_none());
    }
}
