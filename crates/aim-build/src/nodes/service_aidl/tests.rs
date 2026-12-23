use super::*;

#[test]
fn enum_backing_follows_import_and_package_scope_without_parcelable_framing() {
    let mut enums = BTreeMap::new();
    for text in [
        "package first; @Backing(type=\"int\") enum Mode { A=0, }",
        "package second; @Backing(type=\"long\") enum Mode { A=0, }",
        "package own; enum Local { A=0, }",
    ] {
        let (name, backing) = enum_backing(text).unwrap().unwrap();
        enums.insert(name, backing);
    }
    let text = "package own; import first.Mode; interface ITest { Mode read(in Mode mode, in Mode[] modes, in second.Mode other, in Local local); }";
    let mut iface = parse(text).unwrap();
    resolve_enums(&mut iface, text, &enums).unwrap();
    let method = &iface.methods[0];
    assert_eq!(method.ret.name, "int");
    assert_eq!(
        method
            .params
            .iter()
            .map(|p| p.ty.name.as_str())
            .collect::<Vec<_>>(),
        ["int", "int", "long", "int"]
    );
    assert!(method.params[1].ty.array);
    let code = interface_code(&iface, &["read".into()], "fixture").unwrap();
    assert!(code.contains("pub mode: i32"));
    assert!(code.contains("pub other: i64"));
    assert!(!code.contains("write_typed(p"));
    assert!(enum_backing("package bad; @Backing(type=\"byte\") enum Value { A=0, }").is_err());
    let conflict = "package own; import first.Mode; import second.Mode; interface ITest { void read(Mode value); }";
    assert!(resolve_enums(&mut parse(conflict).unwrap(), conflict, &enums).is_err());
}

const SAMPLE: &str = r#"
package android.content;

import android.content.ClipData;
// A comment (with parens)
/** {@hide} */
interface IClipboard {
    const int FLAG = 1 << 0;
    void setPrimaryClip(in ClipData clip, String callingPackage, int userId);
    @EnforcePermission(allOf={"A", "B"})
    @nullable ClipData getPrimaryClip(String pkg);
    oneway void ping(IOnChanged listener) = 7;
    int[] ids(boolean all);
    void setAll(in List<ClipData> clips);
    void token(in byte[] hat);
    parcelable Nested { int x; }
}
"#;

#[test]
fn parses_methods_and_codes() {
    let iface = parse(SAMPLE).unwrap();
    assert_eq!(iface.descriptor(), "android.content.IClipboard");
    let codes: Vec<(&str, u32, bool)> = iface
        .methods
        .iter()
        .map(|m| (m.name.as_str(), m.code, m.oneway))
        .collect();
    assert_eq!(
        codes,
        [
            ("setPrimaryClip", 1, false),
            ("getPrimaryClip", 2, false),
            ("ping", 8, true),
            ("ids", 4, false),
            ("setAll", 5, false),
            ("token", 6, false)
        ]
    );
    assert_eq!(iface.methods[0].params[0].ty.name, "ClipData");
}

#[test]
fn guest_tables_share_all_host_codes_without_host_parcel_types() {
    let iface = parse(SAMPLE).unwrap();
    let tables = interface_codes(&iface, "fixture");
    let host = interface_code(&iface, &["getPrimaryClip".into()], "fixture").unwrap();
    assert!(host.starts_with(&tables));
    assert!(tables.contains("pub const DESCRIPTOR: &str = \"android.content.IClipboard\";"));
    // Selection only controls host codecs: guest tables keep unselected
    // methods too, including explicit AIDL ids (offset from FIRST_CALL).
    assert!(tables.contains("pub const PING: u32 = 8;"));
    assert!(tables.contains("(8, \"ping\"),"));
    assert!(tables.contains("pub const TOKEN: u32 = 6;"));
    assert!(!tables.contains("use super::*"));
    assert!(!tables.contains("Parcel"));
}

#[test]
fn names() {
    assert_eq!(
        camel("checkGrantUriPermission_ignoreNonSystem"),
        "CheckGrantUriPermissionIgnoreNonSystem"
    );
    assert_eq!(snake("setPrimaryClip"), "set_primary_clip");
    assert_eq!(snake("getUIDState"), "get_uid_state");
    assert_eq!(snake("type"), "r#type");
    assert_eq!(snake("async"), "r#async");
    assert_eq!(snake("await"), "r#await");
    assert_eq!(snake("dyn"), "r#dyn");
    assert_eq!(camel("setPrimaryClip"), "SetPrimaryClip");
}

#[test]
fn generic_parcelables_keep_the_whole_parcelable_wire_contract() {
    let iface = parse("package own; interface IQuery { ParceledListSlice<ApplicationInfo> applications(); void put(in Box<PackageInfo> value); }").unwrap();
    let code = interface_code(&iface, &["*".into()], "test").unwrap();
    assert!(code.contains("read_applications_reply<ParceledListSlice: ReadParcelable>"));
    assert!(code.contains("write_typed(p, result);"));
    assert!(!code.contains("write_typed_list"));
    assert!(
        kind(&Type {
            name: "Map".into(),
            args: vec![Type {
                name: "Foo".into(),
                args: vec![],
                array: false
            }],
            array: false
        })
        .is_err()
    );
}

#[test]
fn a_list_of_a_nested_type_is_generic_in_its_own_name() {
    let iface = parse("package own; interface IAm { List<ActivityManager.RunningAppProcessInfo> processes(); }").unwrap();
    let code = interface_code(&iface, &["*".into()], "test").unwrap();
    assert!(code.contains("write_processes_reply<RunningAppProcessInfo: WriteParcelable>"));
    assert!(code.contains("Option<Vec<Option<RunningAppProcessInfo>>>"));
}

#[test]
fn raw_maps_and_file_descriptors_keep_the_java_backend_wire_form() {
    let iface = parse("package own; oneway interface IThread { void bind(in Map services, in FileDescriptor fd, in SharedMemory fonts); }").unwrap();
    let code = interface_code(&iface, &["*".into()], "test").unwrap();
    assert!(code.contains("pub services: Option<Vec<(ParcelValue, ParcelValue)>>,"));
    assert!(code.contains("write_value_map(p, self.services.as_deref());"));
    // `writeRawFileDescriptor`: no presence word, never null.
    assert!(code.contains("pub fd: FileDescriptor,"));
    assert!(code.contains("self.fd.write_to(p);"));
    assert!(code.contains("write_typed(p, self.fonts.as_ref());"));
}

/// `method_name` matches each generated interface's descriptor to its
/// `METHODS`.
#[test]
fn generates_the_method_name_lookup() {
    let code = method_name_code(&["android_os_ia".into(), "android_os_ib".into()]);
    assert!(
        code.contains(
            "pub fn method_name(descriptor: &str, code: u32) -> Option<&'static str> {"
        )
    );
    assert!(code.contains("        android_os_ia::DESCRIPTOR => android_os_ia::METHODS,\n"));
    assert!(code.contains("        android_os_ib::DESCRIPTOR => android_os_ib::METHODS,\n"));
    assert!(code.contains("        _ => return None,\n    };\n"));
}

#[test]
fn generates_typed_methods() {
    let iface = parse(SAMPLE).unwrap();
    let code = interface_code(&iface, &["*".into()], "test").unwrap();
    assert!(code.contains("pub const SET_PRIMARY_CLIP: u32 = 1;"));
    assert!(code.contains("pub struct SetPrimaryClip<ClipData> {"));
    assert!(code.contains("pub fn read_get_primary_clip_reply<ClipData: ReadParcelable>"));
    assert!(code.contains("pub clips: Option<Vec<Option<ClipData>>>,"));
    assert!(code.contains("write_typed_list(p, self.clips.as_deref());"));
    assert!(code.contains("impl<ClipData: WriteParcelable> SetPrimaryClip<ClipData> {"));
    assert!(!code.contains("fn read_ping_reply"));
    assert!(code.contains("pub fn write_ids_reply(p: &mut Parcel, result: &Option<Vec<i32>>)"));
    assert!(code.contains("pub hat: Option<Vec<u8>>,"));
}
