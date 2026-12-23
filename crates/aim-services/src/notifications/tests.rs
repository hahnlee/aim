use super::*;

fn with_full_screen_intent() -> StatusBarNotification {
    let mut sbn = StatusBarNotification {
        package: "com.example".into(),
        uid: 10_123,
        ..Default::default()
    };
    sbn.notification.full_screen_intent = Some(Binder::Local(0x10));
    sbn
}

#[test]
fn takes_the_screen_as_systemui_would() {
    let full_screen = |sbn: &StatusBarNotification, importance, updated| {
        to_post(sbn, "k", importance, updated, None)
            .unwrap()
            .full_screen
    };
    let mut sbn = with_full_screen_intent();
    assert!(full_screen(&sbn, Some(IMPORTANCE_HIGH), false));
    assert!(!full_screen(&sbn, Some(IMPORTANCE_HIGH - 1), false));
    assert!(!full_screen(&sbn, None, false));
    sbn.notification.flags = FLAG_ONLY_ALERT_ONCE;
    assert!(full_screen(&sbn, Some(IMPORTANCE_HIGH), false));
    assert!(!full_screen(&sbn, Some(IMPORTANCE_HIGH), true));
    let mut child = with_full_screen_intent();
    child.notification.group = Some("g".into());
    child.notification.group_alert_behavior = GROUP_ALERT_SUMMARY;
    assert!(!full_screen(&child, Some(IMPORTANCE_HIGH), false));
    let mut bubble = with_full_screen_intent();
    bubble.notification.bubble_flags = BUBBLE_SUPPRESS_NOTIFICATION;
    assert!(!full_screen(&bubble, Some(IMPORTANCE_HIGH), false));
    let mut none = with_full_screen_intent();
    none.notification.full_screen_intent = None;
    assert!(!full_screen(&none, Some(IMPORTANCE_HIGH), false));
}

fn ongoing() -> parcels::Notification {
    let mut n = parcels::Notification {
        flags: FLAG_ONGOING_EVENT,
        ..Default::default()
    };
    n.extras.title = Some("Download".into());
    n
}

#[test]
fn lives_in_the_menu_bar_as_it_would_be_promoted() {
    let mut n = ongoing();
    assert!(!is_live(&n));
    n.extras.colorized = true;
    assert!(is_live(&n));
    n.extras.template = Some("android.app.Notification$ProgressStyle".into());
    assert!(is_live(&n));
    n.extras.template = Some("android.app.Notification$InboxStyle".into());
    assert!(!is_live(&n));
    let mut call = ongoing();
    call.extras.template = Some(parcels::CALL_STYLE.into());
    call.extras.call_type = parcels::CALL_TYPE_ONGOING;
    assert!(is_live(&call));
    call.flags = 0;
    assert!(!is_live(&call));
    call.flags = FLAG_PROMOTED_ONGOING;
    assert!(!is_live(&call));
    let mut promoted = ongoing();
    promoted.flags |= FLAG_PROMOTED_ONGOING;
    assert!(is_live(&promoted));
    promoted.flags |= FLAG_GROUP_SUMMARY;
    assert!(!is_live(&promoted));
    let mut untitled = ongoing();
    untitled.extras.colorized = true;
    untitled.extras.title = None;
    assert!(!is_live(&untitled));
}

#[test]
fn a_running_chronometer_is_live() {
    let mut n = ongoing();
    n.extras.show_chronometer = true;
    n.extras.chronometer_count_down = true;
    n.when = 1_000_000;
    assert!(is_live(&n));
    let now = Now {
        boot_ms: 5_000,
        wall_ms: 900_000,
    };
    assert_eq!(
        to_live(&n, now, None).clock,
        Some(Clock::Counting {
            base_ms: 105_000,
            down: true
        })
    );
    // A custom view's chronometer, paused: it shows what it showed.
    // Not ongoing, as Clock's timers.
    let mut timer = parcels::Notification::default();
    timer.extras.title = None;
    timer.views.custom = true;
    assert!(!is_live(&timer));
    timer.views.chronometer = Some(parcels::ViewChronometer {
        base: 65_000,
        count_down: true,
        started: false,
    });
    assert!(is_live(&timer));
    assert_eq!(
        to_live(&timer, now, None).clock,
        Some(Clock::Stopped { shown_ms: 60_000 })
    );
}

#[test]
fn shows_progress_as_the_template_does() {
    let mut n = ongoing();
    n.extras.progress = Some(30);
    let now = Now {
        boot_ms: 0,
        wall_ms: 0,
    };
    assert_eq!(to_live(&n, now, None).progress, None);
    n.extras.progress_max = Some(20);
    assert_eq!(
        to_live(&n, now, None).progress,
        Some(Progress {
            value: 20,
            max: 20,
            indeterminate: false
        })
    );
    n.extras.short_critical_text = Some("5 km".into());
    assert_eq!(to_live(&n, now, None).text, "5 km");
}
