#![cfg(all(feature = "metrics", feature = "foundations-metrics-backend"))]

use std::hash::{Hash, Hasher};

use foundations::telemetry::metrics::{
    Counter, EncodeMetric, Equivalent, NamedMetric, ReadMostlyFamily, RegistrationMetadata,
    ScrapeFormat, collect_format, register,
};
use foundations::telemetry::settings::{MetricsSettings, ServiceNameFormat};
use serde::Serialize;

mod common;
use common::collect_text;

#[derive(Eq, PartialEq, Serialize)]
struct OwnedRouteLabels {
    method: Box<str>,
    route: Box<str>,
}

impl Hash for OwnedRouteLabels {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.method.as_ref().hash(state);
        self.route.as_ref().hash(state);
    }
}

struct BorrowedRouteLabels<'a> {
    method: &'a str,
    route: &'a str,
}

impl Hash for BorrowedRouteLabels<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.method.hash(state);
        self.route.hash(state);
    }
}

impl Equivalent<OwnedRouteLabels> for BorrowedRouteLabels<'_> {
    fn equivalent(&self, key: &OwnedRouteLabels) -> bool {
        self.method == key.method.as_ref() && self.route == key.route.as_ref()
    }
}

#[test]
fn read_mostly_family_with_borrowed_lookup_collects_text_and_protobuf() {
    let family = ReadMostlyFamily::<OwnedRouteLabels, Counter>::default();
    let key = BorrowedRouteLabels {
        method: "GET",
        route: "/healthz",
    };

    family
        .get_or_create_with(&key, || OwnedRouteLabels {
            method: Box::from(key.method),
            route: Box::from(key.route),
        })
        .inc();

    family
        .get_or_create_with(&key, || panic!("cache hit must not allocate"))
        .inc_by(2);

    register(
        Box::new(NamedMetric::new(
            "facade_read_mostly_requests",
            "Total requests handled.",
            family,
        )) as Box<dyn EncodeMetric>,
        RegistrationMetadata::default(),
    );

    let settings = MetricsSettings {
        service_name_format: ServiceNameFormat::MetricPrefix,
        report_optional: false,
    };

    let text = collect_text(&settings);
    assert!(
        text.contains("undefined_facade_read_mostly_requests{method=\"GET\",route=\"/healthz\"} 3"),
        "collected output was: {text}"
    );

    let protobuf = collect_format(ScrapeFormat::Protobuf, &settings)
        .expect("protobuf metrics should be collectable");
    assert!(!protobuf.is_empty());
    assert!(
        protobuf
            .windows(b"/healthz".len())
            .any(|window| window == b"/healthz")
    );
}
