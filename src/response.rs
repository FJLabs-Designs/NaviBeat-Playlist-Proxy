use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use xmltree::{Element, ParserConfig, XMLNode};

const SUBSONIC: &str = "http://subsonic.org/restapi";

fn number(n: &serde_json::Number) -> String {
    if !n.is_f64() {
        return n.to_string();
    }
    // Python uses a signed exponent with at least two digits.
    let s = format!("{:?}", n.as_f64().unwrap());
    match s.split_once('e') {
        Some((mantissa, exp)) => format!("{mantissa}e{:+03}", exp.parse::<i32>().unwrap()),
        None => s,
    }
}

pub fn dumps(value: &Value) -> Vec<u8> {
    fn emit(out: &mut Vec<u8>, value: &Value) {
        match value {
            Value::Object(map) => {
                out.push(b'{');
                for (i, (key, item)) in map.iter().enumerate() {
                    if i != 0 {
                        out.extend(b", ");
                    }
                    serde_json::to_writer(&mut *out, key).unwrap();
                    out.extend(b": ");
                    emit(out, item);
                }
                out.push(b'}');
            }
            Value::Array(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i != 0 {
                        out.extend(b", ");
                    }
                    emit(out, item);
                }
                out.push(b']');
            }
            Value::Number(n) => out.extend(number(n).as_bytes()),
            _ => serde_json::to_writer(out, value).unwrap(),
        }
    }
    let mut out = Vec::new();
    emit(&mut out, value);
    out
}

enum Document {
    Json(Value),
    Xml(Element, usize),
}

fn parse(payload: &[u8]) -> Result<Option<Document>> {
    if payload.trim_ascii_start().starts_with(b"{") {
        let doc: Value = serde_json::from_slice(payload)?;
        let Some(body) = doc.get("subsonic-response") else {
            return Ok(None);
        };
        ensure!(body.is_object(), "Invalid subsonic-response");
        let ok = body["status"] == "ok" && body.get("playlists").is_some();
        return Ok(ok.then_some(Document::Json(doc)));
    }
    ensure!(
        !payload.contains(&0)
            && !payload.windows(9).any(|w| w == b"<!DOCTYPE")
            && !payload.windows(8).any(|w| w == b"<!ENTITY"),
        "Unsupported XML"
    );
    // xmltree stores only local attribute names. Keep qualified status attributes
    // out of the authentication decision, even when both forms are present.
    let config = ParserConfig::new()
        .whitespace_to_characters(true)
        .cdata_to_characters(true)
        .ignore_comments(true);
    let mut roots = Element::parse_all_with_config(payload, config.clone())?
        .into_iter()
        .filter_map(|node| match node {
            XMLNode::Element(e) => Some(e),
            _ => None,
        });
    let root = roots.next().context("Missing XML root")?;
    ensure!(roots.next().is_none(), "Multiple XML roots");
    let status = if payload.windows(7).any(|w| w == b":status") {
        // Only inspect the already parsed root start tag, skipping the prolog
        // and quoted values. Decode character references with the XML parser.
        static TOKENS: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
            regex::bytes::Regex::new(
                r#"(?s-u)<!--.*?-->|<\?.*?\?>|\sstatus\s*=\s*("[^"]*"|'[^']*')|"[^"]*"|'[^']*'|>"#,
            )
            .unwrap()
        });
        let Some(value) = TOKENS
            .captures_iter(payload)
            .take_while(|c| &c[0] != b">")
            .find_map(|c| c.get(1))
        else {
            return Ok(None);
        };
        let tag = [b"<r status=".as_slice(), value.as_bytes(), b"/>"].concat();
        Element::parse_with_config(tag.as_slice(), config)?
            .attributes
            .get("status")
            .cloned()
    } else {
        root.attributes.get("status").cloned()
    };
    if status.as_deref() != Some("ok") {
        return Ok(None);
    }
    let index = root.children.iter().position(|node| {
        node.as_element()
            .is_some_and(|e| e.name == "playlists" && e.namespace == root.namespace)
    });
    Ok(index.map(|i| Document::Xml(root, i)))
}

pub fn authenticated(payload: &[u8]) -> Result<bool> {
    Ok(parse(payload)?.is_some())
}

fn playlist(value: &Value, user: &str, detail: bool) -> Result<Value> {
    let mut fields = serde_json::Map::new();
    for (key, value) in value.as_object().context("Invalid playlist")? {
        if key != "_art" && (detail || key != "entry") {
            fields.insert(key.clone(), value.clone());
        }
    }
    fields.insert("owner".into(), user.into());
    Ok(Value::Object(fields))
}

fn record(tag: &str, value: &Value, ns: &Option<String>) -> Result<Element> {
    let mut element = Element::new(tag);
    element.namespace = ns.clone();
    for (key, v) in value.as_object().context("Invalid XML record")? {
        if key == "entry" {
            continue;
        }
        let attr = match v {
            Value::String(s) => s.clone(),
            Value::Null => "None".into(),
            Value::Number(n) => number(n),
            _ => v.to_string(),
        };
        element.attributes.insert(key.clone(), attr);
    }
    Ok(element)
}

// ElementTree assigns prefixes in document order but declares them sorted on the root.
fn qualify(element: &mut Element, names: &mut indexmap::IndexMap<String, String>) {
    if let Some(uri) = &element.namespace {
        let index = names.len();
        let prefix = names.entry(uri.clone()).or_insert_with(|| {
            if uri == SUBSONIC {
                String::new()
            } else {
                format!("ns{index}")
            }
        });
        if !prefix.is_empty() {
            element.name = format!("{prefix}:{}", element.name);
        }
    }
    element
        .children
        .retain(|node| !matches!(node, XMLNode::ProcessingInstruction(..)));
    for child in element
        .children
        .iter_mut()
        .filter_map(XMLNode::as_mut_element)
    {
        qualify(child, names);
    }
}

fn xml(mut root: Element) -> Vec<u8> {
    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }
    fn emit(out: &mut String, element: &Element) {
        out.push('<');
        out.push_str(&element.name);
        for (key, value) in &element.attributes {
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            out.push_str(
                &escape(value)
                    .replace('"', "&quot;")
                    .replace('\r', "&#13;")
                    .replace('\n', "&#10;")
                    .replace('\t', "&#09;"),
            );
            out.push('"');
        }
        if element.children.is_empty() {
            out.push_str(" />");
            return;
        }
        out.push('>');
        for node in &element.children {
            match node {
                XMLNode::Element(child) => emit(out, child),
                XMLNode::Text(s) => out.push_str(&escape(s)),
                _ => (),
            }
        }
        out.push_str("</");
        out.push_str(&element.name);
        out.push('>');
    }
    let mut names = indexmap::IndexMap::new();
    qualify(&mut root, &mut names);
    names.sort_by(|_, a, _, b| a.cmp(b));
    let attrs = std::mem::take(&mut root.attributes);
    for (uri, prefix) in names {
        let key = if prefix.is_empty() {
            "xmlns".into()
        } else {
            format!("xmlns:{prefix}")
        };
        root.attributes.insert(key, uri);
    }
    root.attributes.extend(attrs);
    let mut out = String::from("<?xml version='1.0' encoding='utf-8'?>\n");
    emit(&mut out, &root);
    out.into_bytes()
}

fn falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
    }
}

pub fn amend(
    payload: &[u8],
    lists: &crate::Lists,
    virtual_id: Option<&str>,
    user: &str,
) -> Result<Vec<u8>> {
    let id = virtual_id.filter(|s| !s.is_empty());
    let error = json!({"code":70, "message":"Mix not ready"});
    match parse(payload)? {
        None => Ok(payload.to_vec()),
        Some(Document::Json(mut doc)) => {
            let body = doc["subsonic-response"].as_object_mut().unwrap();
            if let Some(id) = id {
                body.shift_remove("playlists");
                if let Some(pl) = lists.get(id) {
                    body.insert("playlist".into(), playlist(pl, user, true)?);
                } else {
                    body.insert("status".into(), "failed".into());
                    body.insert("error".into(), error);
                }
            } else {
                let base = body.get_mut("playlists").unwrap();
                if falsy(base) {
                    *base = json!({});
                }
                let base = base.as_object_mut().context("Invalid playlists")?;
                let mut all = lists
                    .values()
                    .map(|pl| playlist(pl, user, false))
                    .collect::<Result<Vec<_>>>()?;
                if let Some(existing) = base.get_mut("playlist").filter(|v| !falsy(v)) {
                    all.append(existing.as_array_mut().context("Invalid playlist array")?);
                }
                base.insert("playlist".into(), Value::Array(all));
            }
            Ok(dumps(&doc))
        }
        Some(Document::Xml(mut root, index)) => {
            let ns = &root.namespace;
            if let Some(id) = id {
                // ElementTree removes the element's tail text with it.
                let end = root.children[index + 1..]
                    .iter()
                    .position(|n| n.as_element().is_some())
                    .map_or(root.children.len(), |n| index + 1 + n);
                root.children.drain(index..end);
                let node = if let Some(pl) = lists.get(id) {
                    let mut node = record("playlist", &playlist(pl, user, false)?, ns)?;
                    for row in pl["entry"].as_array().context("Invalid playlist entries")? {
                        node.children
                            .push(XMLNode::Element(record("entry", row, ns)?));
                    }
                    node
                } else {
                    root.attributes.insert("status".into(), "failed".into());
                    record("error", &error, ns)?
                };
                root.children.push(XMLNode::Element(node));
            } else {
                let children = &mut root.children[index].as_mut_element().unwrap().children;
                let first = children
                    .iter()
                    .position(|n| n.as_element().is_some())
                    .unwrap_or(children.len());
                let mut added = Vec::with_capacity(lists.len());
                for pl in lists.values() {
                    added.push(XMLNode::Element(record(
                        "playlist",
                        &playlist(pl, user, false)?,
                        ns,
                    )?));
                }
                children.splice(first..first, added);
            }
            Ok(xml(root))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixes() -> crate::Lists {
        crate::Lists::from([
            (
                "z".into(),
                json!({"id":"z","owner":"old","_art":[1],"public":false,"entry":[{"title":"A & <B>","track":1}]}),
            ),
            ("a".into(), json!({"id":"a","entry":[]})),
        ])
    }

    #[test]
    fn python_json() {
        assert_eq!(
            dumps(&json!({"z": ["\u{e9},:\n\"",true,null,{},[]], "a":[1.0,1e-5,1e16]})),
            "{\"z\": [\"\u{e9},:\\n\\\"\", true, null, {}, []], \"a\": [1.0, 1e-05, 1e+16]}"
                .as_bytes()
        );
    }

    #[test]
    fn authentication() {
        for input in [
            r#" {"subsonic-response":{"status":"failed","playlists":{}}}"#,
            r#"{"subsonic-response":{"status":"ok"}}"#,
            "<r status='ok'><nested><playlists/></nested></r>",
            "<r status='ok' xmlns='urn:r'><playlists xmlns='urn:p'/></r>",
            "<r status='failed'><playlists/></r>",
            "<r xmlns:x='urn:x' x:status='ok'><playlists/></r>",
            "<r xmlns:x='urn:x' status='failed' x:status='ok'><playlists/></r>",
        ] {
            assert!(!authenticated(input.as_bytes()).unwrap());
            assert_eq!(
                amend(input.as_bytes(), &mixes(), Some("z"), "user").unwrap(),
                input.as_bytes()
            );
        }
        for input in [
            "{",
            "<r>",
            "<!DOCTYPE r><r/>",
            "<!--<!ENTITY--><r/>",
            "<r/>\0",
            "<r/><r/>",
        ] {
            assert!(authenticated(input.as_bytes()).is_err(), "{input:?}");
        }
    }

    #[test]
    fn json_responses() {
        let input = br#" {"subsonic-response":{"status":"ok","playlists":{"playlist":[{"id":"local"}]},"version":"1"}}"#;
        let lists = mixes();
        assert!(authenticated(input).unwrap());
        assert_eq!(amend(input,&lists,None,"u").unwrap(),br#"{"subsonic-response": {"status": "ok", "playlists": {"playlist": [{"id": "z", "owner": "u", "public": false}, {"id": "a", "owner": "u"}, {"id": "local"}]}, "version": "1"}}"#);
        assert_eq!(amend(input,&lists,Some("z"),"u").unwrap(),br#"{"subsonic-response": {"status": "ok", "version": "1", "playlist": {"id": "z", "owner": "u", "public": false, "entry": [{"title": "A & <B>", "track": 1}]}}}"#);
        assert_eq!(amend(input,&lists,Some("x"),"u").unwrap(),br#"{"subsonic-response": {"status": "failed", "version": "1", "error": {"code": 70, "message": "Mix not ready"}}}"#);
        assert_eq!(lists, mixes());
        let empty = br#"{"subsonic-response":{"status":"ok","playlists":null}}"#;
        assert_eq!(
            amend(empty, &crate::Lists::new(), Some(""), "u").unwrap(),
            br#"{"subsonic-response": {"status": "ok", "playlists": {"playlist": []}}}"#
        );
    }

    #[test]
    fn xml_responses() {
        let input = br#"<s:r xmlns:s="http://subsonic.org/restapi" status="ok"><s:playlists> <s:playlist id="local"/></s:playlists> <s:other/></s:r>"#;
        let decl = "<?xml version='1.0' encoding='utf-8'?>\n";
        assert!(authenticated(input).unwrap());
        let check = |id, user, expected: &str| {
            assert_eq!(
                String::from_utf8(amend(input, &mixes(), id, user).unwrap()).unwrap(),
                format!("{decl}{expected}")
            );
        };
        check(
            None,
            "u",
            r#"<r xmlns="http://subsonic.org/restapi" status="ok"><playlists> <playlist id="z" owner="u" public="false" /><playlist id="a" owner="u" /><playlist id="local" /></playlists> <other /></r>"#,
        );
        check(
            Some("z"),
            "'\"\r\n\t",
            r#"<r xmlns="http://subsonic.org/restapi" status="ok"><other /><playlist id="z" owner="'&quot;&#13;&#10;&#09;" public="false"><entry title="A &amp; &lt;B&gt;" track="1" /></playlist></r>"#,
        );
        check(
            Some("x"),
            "u",
            r#"<r xmlns="http://subsonic.org/restapi" status="failed"><other /><error code="70" message="Mix not ready" /></r>"#,
        );
    }
}
