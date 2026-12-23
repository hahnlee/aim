use super::*;

fn round_trip<T: ReadParcelable + WriteParcelable>(v: &T) -> T {
    let mut p = Parcel::new();
    v.write_to(&mut p);
    let mut r = Reader::new(p.data(), p.objects());
    let back = T::read_from(&mut r).unwrap();
    assert_eq!(r.remaining(), 0);
    back
}

#[test]
fn criteria_compare_fine_or_coarse_accuracy() {
    // new Criteria() with setAccuracy(ACCURACY_COARSE) and
    // setPowerRequirement(POWER_MEDIUM).
    let criteria = Criteria {
        horizontal_accuracy: 1,
        vertical_accuracy: 0,
        speed_accuracy: 0,
        bearing_accuracy: 0,
        power_requirement: 2,
        altitude_required: false,
        bearing_required: false,
        speed_required: false,
        cost_allowed: false,
    };
    let coarse = ProviderProperties::with(2, 2);
    assert!(criteria.met_by("test_provider", Some(&coarse)));
    assert!(!criteria.met_by("fused", Some(&ProviderProperties::with(3, 2))));
    assert!(!criteria.met_by("passive", Some(&coarse)));
    // setAccuracy(ACCURACY_FINE) stores ACCURACY_HIGH.
    let fine = Criteria {
        horizontal_accuracy: 3,
        ..criteria
    };
    assert!(!fine.met_by("test_provider", Some(&coarse)));
    assert!(fine.met_by("gps", Some(&ProviderProperties::with(1, 1))));
}

#[test]
fn locations_round_trip() {
    let l = Location {
        provider: Some("gps".into()),
        fields: HAS_HORIZONTAL_ACCURACY | HAS_ALTITUDE | HAS_SPEED | HAS_MOCK_PROVIDER,
        time_ms: 1_700_000_000_000,
        elapsed_realtime_ns: 5_000_000_000,
        latitude: 37.5,
        longitude: 127.0,
        altitude: 30.0,
        speed: 1.5,
        accuracy: 10.0,
        ..Location::default()
    };
    assert_eq!(round_trip(&l), l);
}

#[test]
fn distance_matches_java() {
    // Location.distanceBetween(0, 0, 0, 1): 111319.49 m on WGS84.
    let d = distance(0.0, 0.0, 0.0, 1.0);
    assert!((d - 111_319.49).abs() < 0.1, "{d}");
    assert_eq!(distance(10.0, 20.0, 10.0, 20.0), 0.0);
}

#[test]
fn work_sources_merge_in_order() {
    let mut w = WorkSource::default();
    w.add_named(10_050, "b");
    w.add_named(10_010, "a");
    w.add_named(10_050, "a");
    w.add_named(10_050, "b");
    assert_eq!(w.uids, [10_010, 10_050, 10_050]);
    let names: Vec<_> = w.names.clone().unwrap().into_iter().flatten().collect();
    assert_eq!(names, ["a", "a", "b"]);
    assert_eq!(round_trip(&w), w);
}

#[test]
fn package_tags() {
    let mut l = PackageTagsList::default();
    l.add("p", Some("t"));
    assert!(l.contains("p", Some("t")));
    assert!(!l.contains("p", None));
    l.add_all("p");
    assert!(l.contains("p", Some("x")));
    l.add("p", Some("y"));
    assert!(l.0["p"].is_empty());
}

#[test]
fn validates_as_the_original() {
    let mut l = Location {
        provider: Some("gps".into()),
        fields: HAS_HORIZONTAL_ACCURACY,
        accuracy: 5.0,
        elapsed_realtime_ns: 10,
        latitude: 1.0,
        ..Location::default()
    };
    assert!(l.validate(0, 20).is_ok());
    assert!(l.validate(11, 20).is_err());
    assert!(l.validate(0, 5).is_err());
    l.latitude = 0.0;
    assert!(l.validate(0, 20).is_err());
    l.fields |= HAS_MOCK_PROVIDER;
    assert!(l.validate(0, 20).is_ok());
}
