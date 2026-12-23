//! The framework AIDL of the native system services (ADR 0013), as Rust:
//! part of `aidl-gen`.
//!
//! The platform's Java AIDL interfaces (IClipboard, IActivityManager, ...)
//! have no NDK or Rust backend: their methods take Java-only parcelables.
//! This generator reads the pinned `.aidl` files of
//! `crates/aim-services/sources.lock` and writes, per interface, its
//! descriptor, every method's transaction code, and for the methods the
//! lock selects the parcel (de)serialization of their arguments and
//! replies over `aim_binder_host::parcel`. A Java-only parcelable is a type
//! parameter implementing `ReadParcelable` or `WriteParcelable`, which its
//! owner provides.
//!
//! The codes follow AIDL's rule (first call transaction plus the method's
//! index, or its explicit id) and are then checked against the image
//! itself: the `TRANSACTION_*` constants of each interface's Java stub in
//! the pinned image's jars, all of them, so a code cannot drift. The few
//! binder interfaces the framework writes by hand (`IContentProvider`)
//! have no AIDL: the codes a native service calls are read from the
//! interface's own constants in the image (`CONSTANTS`).
//!
//! `codes.rs` exposes the same checked tables without host parcel types,
//! for guest daemons using AOSP's `binder::Parcel`.

use crate::fetch::Source;
use crate::lockfile::Lock;
use crate::log::Log;
use aim_android_image::dex::{Dex, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

mod parse;
mod stubs;

use parse::{Interface, Method, Type, enum_backing, parse, resolve_enums, tokens};
pub use stubs::check_own_stubs;
use stubs::{PRELUDE, constants_code, own_interfaces, stub_codes};

pub const LOCK: &str = "crates/aim-services/sources.lock";

/// `android.os.IBinder.FIRST_CALL_TRANSACTION`.
const FIRST_CALL: u32 = 1;

pub fn out() -> PathBuf {
    aim_paths::generated().join("service-aidl")
}

fn snake(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, c) in chars.iter().enumerate() {
        let lower_before = i > 0 && chars[i - 1].is_lowercase();
        let upper_run_ends = i > 0
            && chars[i - 1].is_uppercase()
            && chars.get(i + 1).is_some_and(|n| n.is_lowercase());
        if c.is_uppercase() && (lower_before || upper_run_ends) {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    const KEYWORDS: &[&str] = &[
        "type", "in", "ref", "match", "mod", "fn", "use", "loop", "box", "where", "move", "self",
        "async", "await", "dyn", "try", "yield", "gen",
    ];
    if KEYWORDS.contains(&out.as_str()) {
        format!("r#{out}")
    } else {
        out
    }
}

/// A method's name as a type: its words capitalized, without the
/// underscores some names have (`checkGrantUriPermission_ignoreNonSystem`).
fn camel(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect()
}

/// How a type is marshalled.
enum Kind {
    Void,
    /// Rust type, read expression, write statement (with `{v}` the value).
    Plain(&'static str, &'static str, &'static str),
    /// A Java-only parcelable, as the named type parameter.
    Parcelable(String),
    /// A typed `List` or array; both write a count and typed elements.
    ParcelableList(String),
}

fn kind(ty: &Type) -> Result<Kind, String> {
    let base = ty.name.rsplit('.').next().unwrap_or(&ty.name);
    let string_list = (ty.name == "String" && ty.array)
        || (ty.name == "List" && ty.args.first().is_some_and(|a| a.name == "String"));
    Ok(match (base, ty.array) {
        ("void", false) => Kind::Void,
        _ if string_list => Kind::Plain(
            "Option<Vec<Option<String>>>",
            "read_string_list(r)?",
            "write_string_list(p, {v}.as_deref());",
        ),
        ("List", false) if ty.args.is_empty() => Kind::Plain(
            "Option<Vec<ParcelValue>>",
            "read_array_list(r)?",
            "write_array_list(p, {v}.as_deref());",
        ),
        ("Map", false) if ty.args.is_empty() => Kind::Plain(
            "Option<Vec<(ParcelValue, ParcelValue)>>",
            "read_value_map(r)?",
            "write_value_map(p, {v}.as_deref());",
        ),
        ("byte", true) => Kind::Plain(
            "Option<Vec<u8>>",
            "read_byte_array(r)?",
            "write_byte_array(p, {v}.as_deref());",
        ),
        ("int", true) => Kind::Plain(
            "Option<Vec<i32>>",
            "read_int_array(r)?",
            "write_int_array(p, {v}.as_deref());",
        ),
        ("float", true) => Kind::Plain(
            "Option<Vec<f32>>",
            "read_value_array(r, 4, |r| r.read_f32())?",
            "write_value_array(p, {v}.as_deref(), |p, v| p.write_f32(*v));",
        ),
        ("long", true) => Kind::Plain(
            "Option<Vec<i64>>",
            "read_long_array(r)?",
            "write_long_array(p, {v}.as_deref());",
        ),
        ("boolean", true) => Kind::Plain(
            "Option<Vec<bool>>",
            "read_bool_array(r)?",
            "write_bool_array(p, {v}.as_deref());",
        ),
        ("int", false) => Kind::Plain("i32", "r.read_i32()?", "p.write_i32({v});"),
        ("long", false) => Kind::Plain("i64", "r.read_i64()?", "p.write_i64({v});"),
        ("float", false) => Kind::Plain("f32", "r.read_f32()?", "p.write_f32({v});"),
        // `writeDouble`: the value's 8 bytes, as a long's.
        ("double", false) => Kind::Plain(
            "f64",
            "f64::from_bits(r.read_i64()? as u64)",
            "p.write_i64({v}.to_bits() as i64);",
        ),
        ("boolean", false) => Kind::Plain("bool", "r.read_bool()?", "p.write_bool({v});"),
        ("String", false) => Kind::Plain(
            "Option<String>",
            "r.read_string16()?",
            "p.write_string16({v}.as_deref());",
        ),
        ("IBinder", false) => {
            Kind::Plain("Option<Binder>", "r.read_binder()?", "p.write_binder({v});")
        }
        ("Map", false)
            if ty.args.len() == 2 && ty.args.iter().all(|a| a.name == "String" && !a.array) =>
        {
            Kind::Plain(
                "Option<Vec<(Option<String>, Option<String>)>>",
                "read_string_map(r)?",
                "write_string_map(p, {v}.as_deref());",
            )
        }
        (b, false)
            if b.len() > 1
                && b.starts_with('I')
                && b.chars().nth(1).is_some_and(char::is_uppercase)
                && ty.args.is_empty() =>
        {
            Kind::Plain("Option<Binder>", "r.read_binder()?", "p.write_binder({v});")
        }
        (b, false)
            if b != "List" && b != "Map" && b.chars().next().is_some_and(char::is_uppercase) =>
        {
            // Generic Java parcelables retain their own Parcelable wire format.
            // Their type arguments do not turn them into inline typed arrays.
            for argument in &ty.args {
                kind(argument)?;
            }
            Kind::Parcelable(b.to_string())
        }
        (b, true) if ty.args.is_empty() && b.chars().next().is_some_and(char::is_uppercase) => {
            Kind::ParcelableList(b.to_string())
        }
        ("List", false)
            if ty.args.len() == 1
                && matches!(kind(&ty.args[0])?, Kind::Parcelable(_))
                && !ty.args[0].array =>
        {
            // A nested type (`ActivityManager.RunningAppProcessInfo`) by its
            // own name, as a single one is.
            let element = &ty.args[0].name;
            Kind::ParcelableList(element.rsplit('.').next().unwrap_or(element).to_string())
        }
        _ => return Err(format!("type `{}` is not supported", ty.name)),
    })
}

fn signature(m: &Method) -> String {
    let ty = |t: &Type| {
        let mut s = t.name.clone();
        if !t.args.is_empty() {
            let args: Vec<String> = t.args.iter().map(|a| a.name.clone()).collect();
            s += &format!("<{}>", args.join(", "));
        }
        if t.array {
            s += "[]";
        }
        s
    };
    let params: Vec<String> = m
        .params
        .iter()
        .map(|p| {
            format!("{} {} {}", p.direction, ty(&p.ty), p.name)
                .trim_start()
                .to_string()
        })
        .collect();
    format!(
        "{}{} {}({})",
        if m.oneway { "oneway " } else { "" },
        ty(&m.ret),
        m.name,
        params.join(", ")
    )
}

/// The Rust of one method: its argument struct and reply functions.
fn method_code(m: &Method) -> Result<String, String> {
    let mut generics = Vec::new();
    let mut fields = Vec::new();
    for p in &m.params {
        if p.direction == "out" {
            continue;
        }
        if !matches!(p.direction.as_str(), "" | "in" | "inout") {
            return Err(format!(
                "{}: `{}` parameters are not supported",
                m.name, p.direction
            ));
        }
        match kind(&p.ty)? {
            Kind::Void => return Err(format!("{}: void parameter", m.name)),
            Kind::Plain(ty, read, write) => fields.push((
                snake(&p.name),
                ty.to_string(),
                read.to_string(),
                write.to_string(),
            )),
            Kind::Parcelable(t) => {
                if !generics.contains(&t) {
                    generics.push(t.clone());
                }
                // `FileDescriptor` is written raw (`writeRawFileDescriptor`):
                // the descriptor's object alone, never null, with no
                // presence word.
                let (ty, read, write) = if t == "FileDescriptor" {
                    (
                        t.clone(),
                        format!("{t}::read_from(r)?"),
                        "{v}.write_to(p);".into(),
                    )
                } else {
                    (
                        format!("Option<{t}>"),
                        "read_typed(r)?".into(),
                        "write_typed(p, {v}.as_ref());".into(),
                    )
                };
                fields.push((snake(&p.name), ty, read, write));
            }
            Kind::ParcelableList(t) => {
                if !generics.contains(&t) {
                    generics.push(t.clone());
                }
                fields.push((
                    snake(&p.name),
                    format!("Option<Vec<Option<{t}>>>"),
                    "read_typed_list(r)?".into(),
                    "write_typed_list(p, {v}.as_deref());".into(),
                ));
            }
        }
    }
    let params = if generics.is_empty() {
        String::new()
    } else {
        format!("<{}>", generics.join(", "))
    };
    let bounds = |t: &str| {
        if generics.is_empty() {
            String::new()
        } else {
            let b: Vec<String> = generics.iter().map(|g| format!("{g}: {t}")).collect();
            format!("<{}>", b.join(", "))
        }
    };
    let name = camel(&m.name);
    let mut s = String::new();
    writeln!(s, "    /// `{}`", signature(m)).unwrap();
    writeln!(s, "    #[derive(Debug)]").unwrap();
    writeln!(s, "    pub struct {name}{params} {{").unwrap();
    for (field, ty, _, _) in &fields {
        writeln!(s, "        pub {field}: {ty},").unwrap();
    }
    writeln!(s, "    }}\n").unwrap();
    writeln!(s, "    impl{} {name}{params} {{", bounds("ReadParcelable")).unwrap();
    writeln!(
        s,
        "        /// A call's data: its interface token, then the arguments."
    )
    .unwrap();
    writeln!(
        s,
        "        pub fn read(r: &mut Reader<'_>) -> Result<Self> {{"
    )
    .unwrap();
    writeln!(s, "            r.enforce_interface(DESCRIPTOR)?;").unwrap();
    writeln!(s, "            Ok(Self {{").unwrap();
    for (field, _, read, _) in &fields {
        writeln!(s, "                {field}: {read},").unwrap();
    }
    writeln!(s, "            }})\n        }}\n    }}\n").unwrap();
    writeln!(s, "    impl{} {name}{params} {{", bounds("WriteParcelable")).unwrap();
    writeln!(s, "        pub fn write(&self, p: &mut Parcel) {{").unwrap();
    writeln!(s, "            p.write_interface_token(DESCRIPTOR);").unwrap();
    for (field, _, _, write) in &fields {
        writeln!(
            s,
            "            {}",
            write.replace("{v}", &format!("self.{field}"))
        )
        .unwrap();
    }
    writeln!(s, "        }}\n    }}\n").unwrap();
    if !m.oneway {
        if m.params
            .iter()
            .any(|p| matches!(p.direction.as_str(), "out" | "inout"))
        {
            s += &output_reply_code(m)?;
            return Ok(s);
        }
        let fname = snake(&m.name);
        match kind(&m.ret)? {
            Kind::Void => {
                writeln!(s, "    pub fn write_{fname}_reply(p: &mut Parcel) {{").unwrap();
                writeln!(s, "        p.write_no_exception();\n    }}\n").unwrap();
                writeln!(
                    s,
                    "    pub fn read_{fname}_reply(r: &mut Reader<'_>) -> Result<Returned<()>> {{"
                )
                .unwrap();
                writeln!(s, "        r.read_exception()\n    }}\n").unwrap();
            }
            Kind::Plain(ty, read, write) => {
                let arg = if ty.starts_with("Option<Vec") || ty == "Option<String>" {
                    format!("result: &{ty}")
                } else {
                    format!("result: {ty}")
                };
                writeln!(
                    s,
                    "    pub fn write_{fname}_reply(p: &mut Parcel, {arg}) {{"
                )
                .unwrap();
                writeln!(s, "        p.write_no_exception();").unwrap();
                writeln!(s, "        {}\n    }}\n", write.replace("{v}", "result")).unwrap();
                writeln!(
                    s,
                    "    pub fn read_{fname}_reply(r: &mut Reader<'_>) -> Result<Returned<{ty}>> {{"
                )
                .unwrap();
                writeln!(s, "        Ok(match r.read_exception()? {{").unwrap();
                writeln!(s, "            Ok(()) => Ok({read}),").unwrap();
                writeln!(s, "            Err(e) => Err(e),\n        }})\n    }}\n").unwrap();
            }
            Kind::Parcelable(t) => {
                writeln!(s, "    pub fn write_{fname}_reply<{t}: WriteParcelable>(p: &mut Parcel, result: Option<&{t}>) {{").unwrap();
                writeln!(s, "        p.write_no_exception();").unwrap();
                writeln!(s, "        write_typed(p, result);\n    }}\n").unwrap();
                writeln!(s, "    pub fn read_{fname}_reply<{t}: ReadParcelable>(r: &mut Reader<'_>) -> Result<Returned<Option<{t}>>> {{").unwrap();
                writeln!(s, "        Ok(match r.read_exception()? {{").unwrap();
                writeln!(s, "            Ok(()) => Ok(read_typed(r)?),").unwrap();
                writeln!(s, "            Err(e) => Err(e),\n        }})\n    }}\n").unwrap();
            }
            Kind::ParcelableList(t) => {
                writeln!(s, "    pub fn write_{fname}_reply<{t}: WriteParcelable>(p: &mut Parcel, result: Option<&[Option<{t}>]>) {{").unwrap();
                writeln!(s, "        p.write_no_exception();").unwrap();
                writeln!(s, "        write_typed_list(p, result);\n    }}\n").unwrap();
                writeln!(s, "    pub fn read_{fname}_reply<{t}: ReadParcelable>(r: &mut Reader<'_>) -> Result<Returned<Option<Vec<Option<{t}>>>>> {{").unwrap();
                writeln!(s, "        Ok(match r.read_exception()? {{").unwrap();
                writeln!(s, "            Ok(()) => Ok(read_typed_list(r)?),").unwrap();
                writeln!(s, "            Err(e) => Err(e),\n        }})\n    }}\n").unwrap();
            }
        }
    }
    Ok(s)
}

/// A reply with AIDL `out` or `inout` parameters: the return value first,
/// then each output in declaration order, as the Java Stub writes it.
fn output_reply_code(m: &Method) -> Result<String, String> {
    let mut generics = Vec::new();
    let mut fields = Vec::new();
    let mut add = |name: String, ty: &Type| -> Result<(), String> {
        let (rust, read, write) = match kind(ty)? {
            Kind::Void => return Err(format!("{}: void output", m.name)),
            Kind::Plain(rust, read, write) => {
                (rust.to_string(), read.to_string(), write.to_string())
            }
            Kind::Parcelable(t) => {
                if !generics.contains(&t) {
                    generics.push(t.clone());
                }
                (
                    format!("Option<{t}>"),
                    "read_typed(r)?".into(),
                    "write_typed(p, {v}.as_ref());".into(),
                )
            }
            Kind::ParcelableList(t) => {
                if !generics.contains(&t) {
                    generics.push(t.clone());
                }
                (
                    format!("Option<Vec<Option<{t}>>>"),
                    "read_typed_list(r)?".into(),
                    "write_typed_list(p, {v}.as_deref());".into(),
                )
            }
        };
        fields.push((name, rust, read, write));
        Ok(())
    };
    if !matches!(kind(&m.ret)?, Kind::Void) {
        add("result".into(), &m.ret)?;
    }
    for p in &m.params {
        if matches!(p.direction.as_str(), "out" | "inout") {
            add(snake(&p.name), &p.ty)?;
        }
    }
    let name = format!("{}Reply", camel(&m.name));
    let fname = snake(&m.name);
    let params = if generics.is_empty() {
        String::new()
    } else {
        format!("<{}>", generics.join(", "))
    };
    let bounds = |trait_name: &str| {
        if generics.is_empty() {
            String::new()
        } else {
            format!(
                "<{}>",
                generics
                    .iter()
                    .map(|g| format!("{g}: {trait_name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    };
    let mut s = String::new();
    writeln!(s, "    #[derive(Debug)]\n    pub struct {name}{params} {{").unwrap();
    for (field, ty, _, _) in &fields {
        writeln!(s, "        pub {field}: {ty},").unwrap();
    }
    writeln!(s, "    }}\n").unwrap();
    writeln!(
        s,
        "    pub fn write_{fname}_reply{}(p: &mut Parcel, value: &{name}{params}) {{",
        bounds("WriteParcelable")
    )
    .unwrap();
    writeln!(s, "        p.write_no_exception();").unwrap();
    for (field, _, _, write) in &fields {
        writeln!(
            s,
            "        {}",
            write.replace("{v}", &format!("value.{field}"))
        )
        .unwrap();
    }
    writeln!(s, "    }}\n").unwrap();
    writeln!(s, "    pub fn read_{fname}_reply{}(r: &mut Reader<'_>) -> Result<Returned<{name}{params}>> {{",
        bounds("ReadParcelable")).unwrap();
    writeln!(s, "        Ok(match r.read_exception()? {{").unwrap();
    writeln!(s, "            Ok(()) => Ok({name} {{").unwrap();
    for (field, _, read, _) in &fields {
        writeln!(s, "                {field}: {read},").unwrap();
    }
    writeln!(s, "            }}),").unwrap();
    writeln!(s, "            Err(e) => Err(e),\n        }})\n    }}\n").unwrap();
    Ok(s)
}

fn module_name(descriptor: &str) -> String {
    descriptor.replace('.', "_").to_lowercase()
}

/// `method_name`: the name of an interface's method by its descriptor and
/// code, over every interface generated.
fn method_name_code(modules: &[String]) -> String {
    let mut s = String::new();
    writeln!(
        s,
        "/// The name of `descriptor`'s method `code`, if generated."
    )
    .unwrap();
    writeln!(
        s,
        "pub fn method_name(descriptor: &str, code: u32) -> Option<&'static str> {{"
    )
    .unwrap();
    writeln!(s, "    let methods: &[(u32, &str)] = match descriptor {{").unwrap();
    for m in modules {
        writeln!(s, "        {m}::DESCRIPTOR => {m}::METHODS,").unwrap();
    }
    writeln!(s, "        _ => return None,\n    }};").unwrap();
    writeln!(
        s,
        "    methods.iter().find(|(c, _)| *c == code).map(|(_, name)| *name)\n}}"
    )
    .unwrap();
    s
}

fn interface_codes(iface: &Interface, origin: &str) -> String {
    let mut s = String::new();
    let descriptor = iface.descriptor();
    writeln!(s, "/// `{descriptor}` ({origin})").unwrap();
    writeln!(s, "pub mod {} {{", module_name(&descriptor)).unwrap();
    writeln!(s, "    pub const DESCRIPTOR: &str = \"{descriptor}\";\n").unwrap();
    for m in &iface.methods {
        writeln!(
            s,
            "    pub const {}: u32 = {};",
            snake(&m.name).trim_start_matches("r#").to_uppercase(),
            m.code
        )
        .unwrap();
    }
    writeln!(s, "\n    /// Every method's code and name.").unwrap();
    writeln!(s, "    pub const METHODS: &[(u32, &str)] = &[").unwrap();
    for m in &iface.methods {
        writeln!(s, "        ({}, \"{}\"),", m.code, m.name).unwrap();
    }
    writeln!(s, "    ];\n").unwrap();
    s
}

fn interface_code(iface: &Interface, selected: &[String], origin: &str) -> Result<String, String> {
    let mut s = interface_codes(iface, origin);
    let descriptor = iface.descriptor();
    writeln!(s, "    #[allow(unused_imports)]\n    use super::*;\n").unwrap();
    let all = selected.iter().any(|m| m == "*");
    for name in selected.iter().filter(|m| *m != "*") {
        if !iface.methods.iter().any(|m| &m.name == name) {
            return Err(format!("{descriptor} has no method `{name}`"));
        }
    }
    for m in iface
        .methods
        .iter()
        .filter(|m| all || selected.contains(&m.name))
    {
        s += &method_code(m).map_err(|e| format!("{descriptor}.{e}"))?;
    }
    writeln!(s, "}}\n").unwrap();
    Ok(s)
}

/// Fetches the pinned AIDL, generates the Rust and checks the codes
/// against the image.
pub fn run(log: &mut Log) -> Result<(), String> {
    let lock = Lock::read(&aim_paths::root().join(LOCK))?;
    let tag = lock.get("AOSP_TAG")?;
    let mut files = Vec::new();
    for entry in lock.array("SOURCE_FILES") {
        let source = Source::parse(entry, tag)?;
        files.push((
            source.file(log)?,
            format!("{}/{}", source.project, source.path),
        ));
    }
    let image = fs::canonicalize(aim_paths::original_image()).map_err(|e| e.to_string())?;
    let mut enums = BTreeMap::new();
    for (path, _) in &files {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Some((descriptor, backing)) = enum_backing(&text)? {
            if enums.insert(descriptor.clone(), backing).is_some() {
                return Err(format!("duplicate enum declaration `{descriptor}`"));
            }
        }
    }
    let mut code = PRELUDE.to_string();
    code += "pub mod device_config_write {\n";
    for entry in lock.array("DEVICE_CONFIG_LISTS") {
        let (name, source) = entry.split_once('|').ok_or("bad DeviceConfig list entry")?;
        let source = Source::parse(source, tag)?;
        let text = fs::read_to_string(source.file(log)?).map_err(|e| e.to_string())?;
        let t = tokens(&text)?;
        let start = t
            .windows(2)
            .position(|w| w == ["Arrays.asList", "("])
            .ok_or("DeviceConfig list has no Arrays.asList")?
            + 2;
        let end = t[start..]
            .iter()
            .position(|t| t == ")")
            .ok_or("DeviceConfig list has no closing parenthesis")?
            + start;
        writeln!(code, "pub const {name}: &[&str] = &[").unwrap();
        for token in &t[start..end] {
            if token == "," {
                continue;
            }
            if !token.starts_with('"') || !token.ends_with('"') {
                return Err(format!("non-literal DeviceConfig list entry: {token}"));
            }
            writeln!(code, "{token},").unwrap();
        }
        code += "];\n";
    }
    code += "}\n";
    let mut codes = "// @generated by `cargo aim` (service_aidl) from the pinned AIDL, checked against the image.\n".to_owned();
    let mut modules = Vec::new();
    for entry in lock.array("INTERFACES") {
        let fields: Vec<&str> = entry.split('|').collect();
        let [descriptor, jar, methods] = fields[..] else {
            return Err(format!("{LOCK}: bad INTERFACES entry `{entry}`"));
        };
        let file = format!("/{}.aidl", descriptor.replace('.', "/"));
        let (path, origin) = files
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with(&file))
            .ok_or_else(|| format!("{LOCK}: no SOURCE_FILES entry for {descriptor}"))?;
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut iface = parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        resolve_enums(&mut iface, &text, &enums)?;
        if iface.descriptor() != descriptor {
            return Err(format!(
                "{}: declares {}",
                path.display(),
                iface.descriptor()
            ));
        }
        let (stub, found) = stub_codes(&image, jar, descriptor)?;
        let ours: BTreeMap<String, u32> = iface
            .methods
            .iter()
            .map(|m| (m.name.clone(), m.code))
            .collect();
        if found != descriptor || stub != ours {
            return Err(format!(
                "{descriptor}: the pinned AIDL does not match the image's {jar} (AIDL {ours:?}, stub {stub:?})"
            ));
        }
        let selected: Vec<String> = methods.split(',').map(str::to_string).collect();
        code += &interface_code(&iface, &selected, origin)?;
        codes += &interface_codes(&iface, origin);
        codes += "}\n\n";
        modules.push(module_name(descriptor));
    }
    // libgui's C++-only interfaces have no Java stub to compare against.
    for descriptor in lock.array("NATIVE_INTERFACES") {
        let file = format!("/{}.aidl", descriptor.replace('.', "/"));
        let (path, origin) = files
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with(&file))
            .ok_or_else(|| format!("{LOCK}: no SOURCE_FILES entry for {descriptor}"))?;
        let iface = parse(&fs::read_to_string(path).map_err(|e| e.to_string())?)?;
        if iface.descriptor() != descriptor.as_str() {
            return Err(format!("wrong descriptor: {descriptor}"));
        }
        code += &interface_code(&iface, &[], origin)?;
        codes += &interface_codes(&iface, origin);
        codes += "}\n\n";
    }
    for (mut iface, selected, file) in own_interfaces(&lock)? {
        let text = fs::read_to_string(aim_paths::root().join(&file))
            .map_err(|e| format!("{file}: {e}"))?;
        resolve_enums(&mut iface, &text, &enums)?;
        code += &interface_code(&iface, &selected, &file)?;
        codes += &interface_codes(&iface, &file);
        codes += "}\n\n";
        modules.push(module_name(&iface.descriptor()));
    }
    code += &method_name_code(&modules);
    for entry in lock.array("CONSTANTS") {
        let fields: Vec<&str> = entry.split('|').collect();
        let [descriptor, jar, names] = fields[..] else {
            return Err(format!("{LOCK}: bad CONSTANTS entry `{entry}`"));
        };
        code += &constants_code(&image, jar, descriptor, names)?;
    }
    // Unchanged code keeps its mtime, so cargo does not compile it again.
    crate::cargo::write_if_changed(&out().join("lib.rs"), code.as_bytes(), 0o644)?;
    crate::cargo::write_if_changed(&out().join("codes.rs"), codes.as_bytes(), 0o644)
}

#[cfg(test)]
mod tests;
