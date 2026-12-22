//! The class loader context the package manager gives an app: its shared
//! libraries, as its manifest asks for them and the image declares them.

use aim_apps::apk::Files;
use aim_apps::res::{self, Element, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const ATTR_NAME: u32 = 0x0101_0003;
const ATTR_REQUIRED: u32 = 0x0101_028e;

/// The image's shared libraries and their jars, as `SystemConfig` reads
/// them from `partitions`. Those of the APEXes are left out:
/// `android.ext.adservices` and `android.net.ipsec.ike` are on the boot
/// class path.
pub fn libraries(image: &Path, partitions: &[&str]) -> Result<BTreeMap<String, String>, String> {
    let mut libraries = BTreeMap::new();
    for partition in partitions {
        for dir in ["etc/sysconfig", "etc/permissions"] {
            let Ok(entries) = fs::read_dir(image.join(partition).join(dir)) else {
                continue;
            };
            for entry in entries {
                let path = entry.map_err(|e| e.to_string())?.path();
                // Not a link out of the image (vendor's to /data).
                if path.extension().is_none_or(|e| e != "xml") || !path.is_file() {
                    continue;
                }
                let error = |e: String| format!("{}: {e}", path.display());
                let bytes = fs::read(&path).map_err(|e| error(e.to_string()))?;
                let root = aim_android_xml::read(&bytes).map_err(error)?;
                declared(&root, &mut libraries);
            }
        }
    }
    Ok(libraries)
}

/// Adds the libraries `root` declares. One with dependencies has a context
/// of its own within an app's, which no app here needs: it is left out.
fn declared(root: &aim_android_xml::Element, libraries: &mut BTreeMap<String, String>) {
    for library in root.children().filter(|e| e.name == "library") {
        if let (Some(name), Some(file), None) = (
            library.string("name"),
            library.string("file"),
            library.string("dependency"),
        ) {
            libraries.insert(name.into_owned(), file.into_owned());
        }
    }
}

/// The context of the APK at `path`.
pub fn of(path: &Path, libraries: &BTreeMap<String, String>) -> Result<String, String> {
    Files::open(path)
        .and_then(|apk| res::xml(&apk.file("AndroidManifest.xml")?))
        .map(|manifest| context(&manifest, libraries))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The libraries `manifest` requires, then the optional ones, those the
/// image has.
fn context(manifest: &Element, libraries: &BTreeMap<String, String>) -> String {
    let (mut required, mut optional) = (Vec::new(), Vec::new());
    let application = manifest.children.iter().filter(|e| e.name == "application");
    for library in application.flat_map(|a| &a.children) {
        if library.name != "uses-library" {
            continue;
        }
        let Some(Value::String(name)) = library.attr(ATTR_NAME) else {
            continue;
        };
        if let Some(file) = libraries.get(name) {
            match library.attr(ATTR_REQUIRED) {
                Some(Value::Bool(false)) => optional.push(file),
                _ => required.push(file),
            }
        }
    }
    let jars: Vec<String> = required
        .into_iter()
        .chain(optional)
        .map(|file| format!("PCL[{file}]"))
        .collect();
    if jars.is_empty() {
        "PCL[]".into()
    } else {
        format!("PCL[]{{{}}}", jars.join("#"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aim_apps::res::Attr;

    fn uses(name: &str, required: Option<bool>) -> Element {
        let attr = |id, value| Attr {
            ns: String::new(),
            name: String::new(),
            id,
            value,
            kind: 0,
            data: 0,
        };
        let mut attrs = vec![attr(ATTR_NAME, Value::String(name.into()))];
        attrs.extend(required.map(|r| attr(ATTR_REQUIRED, Value::Bool(r))));
        Element {
            name: "uses-library".into(),
            attrs,
            ..Element::default()
        }
    }

    fn manifest(children: Vec<Element>) -> Element {
        Element {
            name: "manifest".into(),
            children: vec![Element {
                name: "application".into(),
                children,
                ..Element::default()
            }],
            ..Element::default()
        }
    }

    #[test]
    fn required_libraries_come_first_and_absent_ones_are_left_out() {
        let mut libraries = BTreeMap::new();
        let xml = br#"<permissions>
            <library name="a" file="/a.jar"/>
            <library name="b" file="/b.jar"/>
            <library name="c" file="/c.jar" dependency="a"/>
        </permissions>"#;
        declared(&aim_android_xml::read(xml).unwrap(), &mut libraries);
        let app = manifest(vec![
            uses("a", Some(false)),
            uses("absent", Some(false)),
            uses("b", None),
        ]);
        assert_eq!(context(&app, &libraries), "PCL[]{PCL[/b.jar]#PCL[/a.jar]}");
        assert_eq!(context(&manifest(Vec::new()), &libraries), "PCL[]");
        assert!(!libraries.contains_key("c"));
    }
}
