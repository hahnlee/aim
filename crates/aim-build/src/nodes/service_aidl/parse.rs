//! Reading AIDL interfaces.

use super::*;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Type {
    pub(super) name: String,
    pub(super) args: Vec<Type>,
    pub(super) array: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Param {
    pub(super) direction: String,
    pub(super) ty: Type,
    pub(super) name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Method {
    pub(super) name: String,
    pub(super) oneway: bool,
    pub(super) ret: Type,
    pub(super) params: Vec<Param>,
    pub(super) code: u32,
}

#[derive(Debug, PartialEq)]
pub(super) struct Interface {
    pub(super) package: String,
    pub(super) name: String,
    pub(super) oneway: bool,
    pub(super) methods: Vec<Method>,
}

impl Interface {
    pub(super) fn descriptor(&self) -> String {
        format!("{}.{}", self.package, self.name)
    }
}

pub(super) fn tokens(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if text[char_offset(&chars, i)..].starts_with("//") {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if text[char_offset(&chars, i)..].starts_with("/*") {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '"' {
            let start = i;
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                i += if chars[i] == '\\' { 2 } else { 1 };
            }
            i += 1;
            out.push(chars[start..i.min(chars.len())].iter().collect());
        } else if c.is_alphanumeric() || c == '_' || c == '.' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
        } else {
            out.push(c.to_string());
            i += 1;
        }
    }
    Ok(out)
}

fn char_offset(chars: &[char], i: usize) -> usize {
    chars[..i].iter().map(|c| c.len_utf8()).sum()
}

/// Resolve enum arguments from their pinned declarations, rather than treating
/// every named value as a nullable Java Parcelable (#829).
pub(super) fn enum_backing(text: &str) -> Result<Option<(String, String)>, String> {
    let t = tokens(text)?;
    let Some(at) = t.iter().position(|token| token == "enum") else {
        return Ok(None);
    };
    let package = t
        .windows(3)
        .find(|w| w[0] == "package" && w[2] == ";")
        .ok_or("enum has no package")?[1]
        .clone();
    let name = t.get(at + 1).ok_or("enum has no name")?;
    if t.get(at + 2).map(String::as_str) != Some("{") {
        return Err("enum has no body".into());
    }
    let mut backing = "int".to_owned();
    if let Some(annotation) = t[..at]
        .windows(2)
        .position(|w| w[0] == "@" && w[1] == "Backing")
    {
        let value = t
            .get(annotation..annotation + 7)
            .ok_or("incomplete enum backing")?;
        if value[2] != "(" || value[3] != "type" || value[4] != "=" || value[6] != ")" {
            return Err("invalid enum backing annotation".into());
        }
        backing = value[5].trim_matches('"').to_owned();
    }
    if !matches!(backing.as_str(), "int" | "long") {
        return Err(format!(
            "unsupported enum backing `{backing}` for {package}.{name}"
        ));
    }
    Ok(Some((format!("{package}.{name}"), backing)))
}

pub(super) fn resolve_enums(
    iface: &mut Interface,
    text: &str,
    enums: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut imports = BTreeMap::new();
    for declaration in tokens(text)?.windows(3) {
        if declaration[0] == "import" && declaration[2] == ";" {
            let full = &declaration[1];
            let name = full.rsplit('.').next().unwrap().to_owned();
            if imports.insert(name.clone(), full.clone()).is_some() {
                return Err(format!("duplicate imported type `{name}`"));
            }
        }
    }
    fn resolve(
        ty: &mut Type,
        package: &str,
        imports: &BTreeMap<String, String>,
        enums: &BTreeMap<String, String>,
    ) {
        let full = if ty.name.contains('.') {
            ty.name.clone()
        } else {
            imports
                .get(&ty.name)
                .cloned()
                .unwrap_or_else(|| format!("{package}.{}", ty.name))
        };
        if let Some(backing) = enums.get(&full) {
            ty.name.clone_from(backing);
        }
        for arg in &mut ty.args {
            resolve(arg, package, imports, enums);
        }
    }
    for method in &mut iface.methods {
        resolve(&mut method.ret, &iface.package, &imports, enums);
        for param in &mut method.params {
            resolve(&mut param.ty, &iface.package, &imports, enums);
        }
    }
    Ok(())
}

struct Parser {
    t: Vec<String>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> &str {
        self.t.get(self.i).map_or("", String::as_str)
    }

    pub(super) fn next(&mut self) -> Result<String, String> {
        let t = self.t.get(self.i).cloned().ok_or("unexpected end")?;
        self.i += 1;
        Ok(t)
    }

    fn expect(&mut self, want: &str) -> Result<(), String> {
        let got = self.next()?;
        if got != want {
            return Err(format!("expected `{want}`, found `{got}`"));
        }
        Ok(())
    }

    /// Skips annotations (`@Name` with optional balanced arguments).
    fn annotations(&mut self) -> Result<(), String> {
        while self.peek() == "@" {
            self.i += 2;
            if self.peek() == "(" {
                self.balanced("(", ")")?;
            }
        }
        Ok(())
    }

    fn balanced(&mut self, open: &str, close: &str) -> Result<(), String> {
        self.expect(open)?;
        let mut depth = 1;
        while depth > 0 {
            let t = self.next()?;
            if t == open {
                depth += 1;
            } else if t == close {
                depth -= 1;
            }
        }
        Ok(())
    }

    pub(super) fn ty(&mut self) -> Result<Type, String> {
        self.annotations()?;
        let name = self.next()?;
        let mut args = Vec::new();
        if self.peek() == "<" {
            self.i += 1;
            loop {
                args.push(self.ty()?);
                match self.next()?.as_str() {
                    "," => continue,
                    ">" => break,
                    other => return Err(format!("bad type argument list at `{other}`")),
                }
            }
        }
        let mut array = false;
        while self.peek() == "[" {
            self.expect("[")?;
            self.expect("]")?;
            array = true;
        }
        Ok(Type { name, args, array })
    }
}

pub(super) fn parse(text: &str) -> Result<Interface, String> {
    let mut p = Parser {
        t: tokens(text)?,
        i: 0,
    };
    let mut package = String::new();
    loop {
        p.annotations()?;
        match p.peek() {
            "package" => {
                p.i += 1;
                package = p.next()?;
                p.expect(";")?;
            }
            // An import, or a parcelable declared without a body.
            "import" | "parcelable" => while p.next()? != ";" {},
            "oneway" | "interface" => break,
            other => return Err(format!("expected an interface, found `{other}`")),
        }
    }
    let oneway = p.peek() == "oneway";
    if oneway {
        p.i += 1;
    }
    p.expect("interface")?;
    let name = p.next()?;
    p.expect("{")?;
    let mut methods = Vec::new();
    loop {
        p.annotations()?;
        match p.peek() {
            "}" => break,
            "const" => while p.next()? != ";" {},
            "parcelable" | "enum" | "union" | "interface" => {
                while p.peek() != "{" {
                    p.i += 1;
                }
                p.balanced("{", "}")?;
            }
            _ => {
                let method_oneway = p.peek() == "oneway";
                if method_oneway {
                    p.i += 1;
                }
                let ret = p.ty()?;
                let name = p.next()?;
                p.expect("(")?;
                let mut params = Vec::new();
                while p.peek() != ")" {
                    p.annotations()?;
                    // Empty when implicit (`in`).
                    let direction = match p.peek() {
                        "in" | "out" | "inout" => p.next()?,
                        _ => String::new(),
                    };
                    let ty = p.ty()?;
                    params.push(Param {
                        direction,
                        ty,
                        name: p.next()?,
                    });
                    if p.peek() == "," {
                        p.i += 1;
                    }
                }
                p.expect(")")?;
                let code = if p.peek() == "=" {
                    p.i += 1;
                    let id: u32 = p.next()?.parse().map_err(|_| "bad transaction id")?;
                    FIRST_CALL + id
                } else {
                    FIRST_CALL + methods.len() as u32
                };
                p.expect(";")?;
                methods.push(Method {
                    name,
                    oneway: oneway || method_oneway,
                    ret,
                    params,
                    code,
                });
            }
        }
    }
    Ok(Interface {
        package,
        name,
        oneway,
        methods,
    })
}
