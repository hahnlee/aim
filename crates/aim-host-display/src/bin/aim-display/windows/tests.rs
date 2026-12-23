use super::*;

#[test]
fn task_colors_survive_bounds_updates_and_host_handoff() {
    let mut state = State {
        screen: Screen {
            width: 1920.0,
            height: 1080.0,
            scale: 2.0,
        },
        device: std::ptr::null_mut(),
        tasks: HashMap::new(),
        infos: HashMap::new(),
        front: None,
        held: None,
        generation: 0,
        applying: false,
        order: Vec::new(),
        splash: None,
    };
    let colors = Record {
        op: window::COLORS,
        task: 42,
        primary_color: 0xff123456,
        background_color: 0xffabcdef,
        ..Default::default()
    };
    note(&mut state, &colors);
    // Colors can arrive before the task has bounds, and survive a
    // subsequent resize. A new window owner gets both, even unset.
    let info = note(
        &mut state,
        &Record {
            op: window::TASK,
            task: 42,
            bounds: [100, 200, 900, 1000],
            ..Default::default()
        },
    );
    assert_eq!(info.color_record(42), colors);
    assert_eq!(
        note(
            &mut state,
            &Record {
                task: 43,
                ..Default::default()
            }
        )
        .primary_color,
        0
    );
    let clear = Record {
        primary_color: 0,
        background_color: 0,
        ..colors
    };
    assert_eq!(note(&mut state, &clear).color_record(42), clear);
    // A removed task's metadata is dropped by the routing owner.
    state.infos.remove(&42);
    assert_eq!(
        note(
            &mut state,
            &Record {
                task: 42,
                ..Default::default()
            }
        )
        .primary_color,
        0
    );
}

#[test]
fn only_pip_windows_intercept_zoom() {
    let mut state = State {
        screen: Screen {
            width: 1920.0,
            height: 1080.0,
            scale: 2.0,
        },
        device: std::ptr::null_mut(),
        tasks: HashMap::new(),
        infos: HashMap::new(),
        front: None,
        held: None,
        generation: 0,
        applying: false,
        order: Vec::new(),
        splash: None,
    };
    let window = std::ptr::without_provenance_mut(1);
    state.tasks.insert(
        42,
        TaskWindow {
            window,
            layer: std::ptr::null_mut(),
            view: std::ptr::null_mut(),
            bounds: [0, 0, 100, 100],
            visible: true,
            closed: false,
            moved: None,
            user: None,
            full_screen: FullScreen::default(),
            app_hidden: false,
        },
    );
    note(
        &mut state,
        &Record {
            op: window::PINNED,
            task: 42,
            ..Default::default()
        },
    );
    assert_eq!(pip_to_expand(&state, window), Some(42));
    assert_eq!(pip_to_expand(&state, std::ptr::null_mut()), None);
    state.applying = true;
    assert_eq!(pip_to_expand(&state, window), None);
    state.applying = false;
    state.tasks.get_mut(&42).unwrap().closed = true;
    assert_eq!(pip_to_expand(&state, window), None);
    state.tasks.get_mut(&42).unwrap().closed = false;
    note(
        &mut state,
        &Record {
            op: window::UNPINNED,
            task: 42,
            ..Default::default()
        },
    );
    assert_eq!(pip_to_expand(&state, window), None);
}
