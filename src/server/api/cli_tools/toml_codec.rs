//! Lightweight TOML 1.0 parser/serializer matching `confbox` (`parseTOML` / `stringifyTOML`)
//! used by `codex-settings`, `jcode-settings`, `forge-settings`, and `codewhale-settings`,
//! plus the flat-section parser used by `deepseek-tui-settings`.

use serde_json::{Map, Number, Value};

/// Parse a TOML document into a `serde_json::Map<String, Value>` preserving insertion order.
pub fn parse_toml(input: &str) -> Result<Map<String, Value>, String> {
    let mut root = Map::new();
    let mut current_path: Vec<String> = Vec::new();
    let mut in_array_table = false;

    let lines: Vec<&str> = input.lines().collect();
    let mut idx = 0usize;

    while idx < lines.len() {
        let raw_line = lines[idx];
        let trimmed = raw_line.trim();
        idx += 1;

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // Array of tables: [[section.sub]]
        if trimmed.starts_with("[[") {
            let line_no_comment = strip_inline_comment(trimmed);
            let inner = line_no_comment
                .strip_prefix("[[")
                .and_then(|s| s.strip_suffix("]]"))
                .ok_or_else(|| format!("Invalid array-of-tables header: {trimmed}"))?;
            let path = parse_dotted_key(inner.trim())?;
            if path.is_empty() {
                return Err("Empty array-of-tables header".into());
            }
            ensure_array_table(&mut root, &path)?;
            current_path = path;
            in_array_table = true;
            continue;
        }

        // Standard table header: [section.sub]
        if trimmed.starts_with('[') {
            let line_no_comment = strip_inline_comment(trimmed);
            let inner = line_no_comment
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .ok_or_else(|| format!("Invalid table header: {trimmed}"))?;
            let path = parse_dotted_key(inner.trim())?;
            if path.is_empty() {
                return Err("Empty table header".into());
            }
            ensure_table_path(&mut root, &path)?;
            current_path = path;
            in_array_table = false;
            continue;
        }

        // Key = value (possibly spanning multiple lines for arrays / multiline strings / inline tables)
        let (key_part, val_start) = split_key_value(trimmed)
            .ok_or_else(|| format!("Invalid TOML assignment: {trimmed}"))?;
        let key_path = parse_dotted_key(key_part.trim())?;
        if key_path.is_empty() {
            return Err("Empty key in TOML assignment".into());
        }

        let mut val_buf = val_start.trim_start().to_string();
        while needs_continuation(&val_buf) && idx < lines.len() {
            val_buf.push('\n');
            val_buf.push_str(lines[idx]);
            idx += 1;
        }

        let value = parse_value(val_buf.trim())?;

        let target = if in_array_table {
            get_current_array_table_mut(&mut root, &current_path)?
        } else {
            ensure_table_path(&mut root, &current_path)?
        };
        insert_nested(target, &key_path, value)?;
    }

    Ok(root)
}

/// Serialize a `serde_json::Map<String, Value>` into standard TOML 1.0 (preserving key order).
pub fn stringify_toml(map: &Map<String, Value>) -> String {
    let mut out = String::new();
    write_table(&mut out, &[], map, true);
    out
}

/// Set a nested value by dotted key path (`setNestedSection` in `codex-settings/route.js`).
pub fn set_nested_section(root: &mut Map<String, Value>, dotted_key: &str, value: Value) {
    let keys: Vec<&str> = dotted_key.split('.').collect();
    if keys.is_empty() {
        return;
    }
    let mut cur = root;
    for key in &keys[..keys.len() - 1] {
        let entry = cur
            .entry((*key).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let Some(obj) = entry.as_object_mut() else {
            return;
        };
        cur = obj;
    }
    if let Some(last) = keys.last() {
        cur.insert((*last).to_string(), value);
    }
}

/// Delete a nested key by dotted key path (`deleteNestedSection` in `codex-settings/route.js`).
pub fn delete_nested_section(root: &mut Map<String, Value>, dotted_key: &str) {
    let keys: Vec<&str> = dotted_key.split('.').collect();
    if keys.is_empty() {
        return;
    }
    let mut cur = root;
    for key in &keys[..keys.len() - 1] {
        let Some(next) = cur.get_mut(*key).and_then(Value::as_object_mut) else {
            return;
        };
        cur = next;
    }
    if let Some(last) = keys.last() {
        cur.remove(*last);
    }
}

/// Simple flat-section TOML parser matching `deepseek-tui-settings/route.js` (`parseToml`),
/// where `[providers.openai]` is stored as top-level key `"providers.openai"`.
pub fn parse_flat_toml(content: &str) -> Map<String, Value> {
    let mut result = Map::new();
    let mut current_section: Option<String> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if !inner.is_empty() && !inner.contains(']') {
                let sec = inner.to_string();
                result
                    .entry(sec.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                current_section = Some(sec);
                continue;
            }
        }
        if let Some((raw_k, raw_v)) = trimmed.split_once('=') {
            let key = raw_k.trim();
            if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                let v_trimmed = raw_v.trim();
                let parsed_val = if let Some(inner) = v_trimmed
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                {
                    if !inner.contains('"') {
                        inner.to_string()
                    } else {
                        v_trimmed.to_string()
                    }
                } else {
                    v_trimmed.to_string()
                };
                if let Some(sec) = &current_section {
                    if let Some(Value::Object(obj)) = result.get_mut(sec) {
                        obj.insert(key.to_string(), Value::String(parsed_val));
                    }
                } else {
                    result.insert(key.to_string(), Value::String(parsed_val));
                }
            }
        }
    }

    result
}

// ── Serializer internals ─────────────────────────────────────────────────────

fn write_table(out: &mut String, path: &[String], map: &Map<String, Value>, is_root: bool) {
    let mut scalars: Vec<(&String, &Value)> = Vec::new();
    let mut subtables: Vec<(&String, &Map<String, Value>)> = Vec::new();
    let mut array_tables: Vec<(&String, &Vec<Value>)> = Vec::new();

    for (k, v) in map {
        match v {
            Value::Null => continue,
            Value::Object(sub) => subtables.push((k, sub)),
            Value::Array(arr) if !arr.is_empty() && arr.iter().all(|item| item.is_object()) => {
                array_tables.push((k, arr));
            }
            _ => scalars.push((k, v)),
        }
    }

    if !is_root && (!scalars.is_empty() || (subtables.is_empty() && array_tables.is_empty())) {
        if !out.is_empty() && !out.ends_with("\n\n") {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        out.push('[');
        out.push_str(&format_table_path(path));
        out.push_str("]\n");
    }

    for (k, v) in scalars {
        out.push_str(&format_key(k));
        out.push_str(" = ");
        out.push_str(&format_value(v));
        out.push('\n');
    }

    for (k, sub) in subtables {
        let mut child_path = path.to_vec();
        child_path.push(k.clone());
        write_table(out, &child_path, sub, false);
    }

    for (k, arr) in array_tables {
        let mut child_path = path.to_vec();
        child_path.push(k.clone());
        for item in arr {
            if let Value::Object(obj) = item {
                if !out.is_empty() && !out.ends_with("\n\n") {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push('\n');
                }
                out.push_str("[[");
                out.push_str(&format_table_path(&child_path));
                out.push_str("]]\n");
                write_table(out, &child_path, obj, true);
            }
        }
    }
}

fn format_table_path(path: &[String]) -> String {
    path.iter()
        .map(|s| format_key(s))
        .collect::<Vec<_>>()
        .join(".")
}

fn format_key(key: &str) -> String {
    let is_bare = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if is_bare {
        key.to_string()
    } else {
        format_toml_string(key)
    }
}

fn format_toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c == '\x7F' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_value(val: &Value) -> String {
    match val {
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format_toml_string(s),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(format_value).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let pairs: Vec<String> = map
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| format!("{} = {}", format_key(k), format_value(v)))
                .collect();
            format!("{{ {} }}", pairs.join(", "))
        }
        Value::Null => "\"\"".to_string(),
    }
}

// ── Parser internals ─────────────────────────────────────────────────────────

fn ensure_table_path<'a>(
    root: &'a mut Map<String, Value>,
    path: &[String],
) -> Result<&'a mut Map<String, Value>, String> {
    let mut cur = root;
    for seg in path {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Array(arr) = entry {
            let last = arr
                .last_mut()
                .and_then(Value::as_object_mut)
                .ok_or_else(|| format!("TOML path segment '{seg}' is not a table"))?;
            cur = last;
        } else if let Value::Object(obj) = entry {
            cur = obj;
        } else {
            return Err(format!("TOML path conflict at '{seg}'"));
        }
    }
    Ok(cur)
}

fn ensure_array_table(root: &mut Map<String, Value>, path: &[String]) -> Result<(), String> {
    let Some((last, prefix)) = path.split_last() else {
        return Err("Empty array table path".into());
    };
    let parent = ensure_table_path(root, prefix)?;
    let entry = parent
        .entry(last.clone())
        .or_insert_with(|| Value::Array(Vec::new()));
    let arr = entry
        .as_array_mut()
        .ok_or_else(|| format!("TOML key '{last}' is not an array of tables"))?;
    arr.push(Value::Object(Map::new()));
    Ok(())
}

fn get_current_array_table_mut<'a>(
    root: &'a mut Map<String, Value>,
    path: &[String],
) -> Result<&'a mut Map<String, Value>, String> {
    let Some((last, prefix)) = path.split_last() else {
        return Ok(root);
    };
    let parent = ensure_table_path(root, prefix)?;
    parent
        .get_mut(last)
        .and_then(Value::as_array_mut)
        .and_then(|arr| arr.last_mut())
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("Array table '{last}' not found"))
}

fn insert_nested(
    target: &mut Map<String, Value>,
    key_path: &[String],
    value: Value,
) -> Result<(), String> {
    let Some((last, prefix)) = key_path.split_last() else {
        return Err("Empty key path".into());
    };
    let table = ensure_table_path(target, prefix)?;
    table.insert(last.clone(), value);
    Ok(())
}

fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'#' {
            return s[..i].trim_end();
        }
    }
    s.trim_end()
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'=' {
            return Some((&line[..i], &line[i + 1..]));
        }
    }
    None
}

fn parse_dotted_key(raw: &str) -> Result<Vec<String>, String> {
    let mut keys = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let key = if chars[i] == '"' {
            let (s, next) = parse_basic_string_chars(&chars, i)?;
            i = next;
            s
        } else if chars[i] == '\'' {
            let (s, next) = parse_literal_string_chars(&chars, i)?;
            i = next;
            s
        } else {
            let start = i;
            while i < chars.len() && chars[i] != '.' && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[start..i].iter().collect::<String>()
        };
        keys.push(key);
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i < chars.len() {
            if chars[i] == '.' {
                i += 1;
            } else {
                return Err(format!(
                    "Unexpected character '{}' in TOML key '{raw}'",
                    chars[i]
                ));
            }
        }
    }
    Ok(keys)
}

fn needs_continuation(buf: &str) -> bool {
    let trimmed = buf.trim_start();
    if let Some(rest) = trimmed.strip_prefix("\"\"\"") {
        return !has_closing_triple_double(rest);
    }
    if let Some(rest) = trimmed.strip_prefix("'''") {
        return !rest.contains("'''");
    }

    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut in_comment = false;

    for b in trimmed.bytes() {
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'#' => in_comment = true,
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'[' => bracket_depth += 1,
                b']' => bracket_depth -= 1,
                b'{' => brace_depth += 1,
                b'}' => brace_depth -= 1,
                _ => {}
            }
        }
    }

    bracket_depth > 0 || brace_depth > 0
}

fn has_closing_triple_double(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
            return true;
        }
        i += 1;
    }
    false
}

fn parse_value(raw: &str) -> Result<Value, String> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("\"\"\"") {
        let rest = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
            .unwrap_or(rest);
        let end = find_closing_triple_double(rest)
            .ok_or_else(|| "Unterminated multiline basic string".to_string())?;
        let content = unescape_basic_string(&rest[..end])?;
        return Ok(Value::String(content));
    }
    if let Some(rest) = s.strip_prefix("'''") {
        let rest = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
            .unwrap_or(rest);
        let end = rest
            .find("'''")
            .ok_or_else(|| "Unterminated multiline literal string".to_string())?;
        return Ok(Value::String(rest[..end].to_string()));
    }

    let cleaned = strip_inline_comment(s);
    if cleaned.starts_with('"') {
        let chars: Vec<char> = cleaned.chars().collect();
        let (val, _) = parse_basic_string_chars(&chars, 0)?;
        return Ok(Value::String(val));
    }
    if cleaned.starts_with('\'') {
        let chars: Vec<char> = cleaned.chars().collect();
        let (val, _) = parse_literal_string_chars(&chars, 0)?;
        return Ok(Value::String(val));
    }
    if cleaned.starts_with('[') && cleaned.ends_with(']') {
        let inner = &cleaned[1..cleaned.len() - 1];
        let items = split_top_level_commas(inner);
        let mut out = Vec::new();
        for item in items {
            let trimmed = strip_comments_multiline(&item);
            if trimmed.trim().is_empty() {
                continue;
            }
            out.push(parse_value(trimmed.trim())?);
        }
        return Ok(Value::Array(out));
    }
    if cleaned.starts_with('{') && cleaned.ends_with('}') {
        let inner = &cleaned[1..cleaned.len() - 1];
        let items = split_top_level_commas(inner);
        let mut obj = Map::new();
        for item in items {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (k_part, v_part) = split_key_value(trimmed)
                .ok_or_else(|| format!("Invalid inline table entry: {trimmed}"))?;
            let k_path = parse_dotted_key(k_part.trim())?;
            let val = parse_value(v_part.trim())?;
            insert_nested(&mut obj, &k_path, val)?;
        }
        return Ok(Value::Object(obj));
    }
    if cleaned == "true" {
        return Ok(Value::Bool(true));
    }
    if cleaned == "false" {
        return Ok(Value::Bool(false));
    }

    let num_clean = cleaned.replace('_', "");
    if let Some(hex) = num_clean.strip_prefix("0x") {
        if let Ok(i) = i64::from_str_radix(hex, 16) {
            return Ok(Value::Number(Number::from(i)));
        }
    }
    if let Some(oct) = num_clean.strip_prefix("0o") {
        if let Ok(i) = i64::from_str_radix(oct, 8) {
            return Ok(Value::Number(Number::from(i)));
        }
    }
    if let Some(bin) = num_clean.strip_prefix("0b") {
        if let Ok(i) = i64::from_str_radix(bin, 2) {
            return Ok(Value::Number(Number::from(i)));
        }
    }
    if let Ok(i) = num_clean.parse::<i64>() {
        return Ok(Value::Number(Number::from(i)));
    }
    if let Ok(f) = num_clean.parse::<f64>() {
        if let Some(n) = Number::from_f64(f) {
            return Ok(Value::Number(n));
        }
    }

    // Dates / bare fallback values preserved as strings
    Ok(Value::String(cleaned.to_string()))
}

fn find_closing_triple_double(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_basic_string_chars(chars: &[char], start: usize) -> Result<(String, usize), String> {
    let mut i = start + 1;
    let mut raw = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            raw.push(ch);
            raw.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '"' {
            let unescaped = unescape_basic_string(&raw)?;
            return Ok((unescaped, i + 1));
        }
        raw.push(ch);
        i += 1;
    }
    Err("Unterminated basic string".into())
}

fn parse_literal_string_chars(chars: &[char], start: usize) -> Result<(String, usize), String> {
    let mut i = start + 1;
    let mut out = String::new();
    while i < chars.len() {
        if chars[i] == '\'' {
            return Ok((out, i + 1));
        }
        out.push(chars[i]);
        i += 1;
    }
    Err("Unterminated literal string".into())
}

fn unescape_basic_string(raw: &str) -> Result<String, String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                '"' => {
                    out.push('"');
                    i += 2;
                }
                '\\' => {
                    out.push('\\');
                    i += 2;
                }
                'n' => {
                    out.push('\n');
                    i += 2;
                }
                'r' => {
                    out.push('\r');
                    i += 2;
                }
                't' => {
                    out.push('\t');
                    i += 2;
                }
                'b' => {
                    out.push('\x08');
                    i += 2;
                }
                'f' => {
                    out.push('\x0C');
                    i += 2;
                }
                'u' if i + 5 < chars.len() => {
                    let hex: String = chars[i + 2..i + 6].iter().collect();
                    let cp = u32::from_str_radix(&hex, 16)
                        .map_err(|_| format!("Invalid unicode escape \\u{hex}"))?;
                    if let Some(c) = char::from_u32(cp) {
                        out.push(c);
                    }
                    i += 6;
                }
                'U' if i + 9 < chars.len() => {
                    let hex: String = chars[i + 2..i + 10].iter().collect();
                    let cp = u32::from_str_radix(&hex, 16)
                        .map_err(|_| format!("Invalid unicode escape \\U{hex}"))?;
                    if let Some(c) = char::from_u32(cp) {
                        out.push(c);
                    }
                    i += 10;
                }
                '\n' | '\r' => {
                    // Line-ending backslash trims following whitespace in multiline strings
                    i += 2;
                    while i < chars.len() && chars[i].is_whitespace() {
                        i += 1;
                    }
                }
                other => {
                    out.push('\\');
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn strip_comments_multiline(s: &str) -> String {
    s.lines()
        .map(strip_inline_comment)
        .collect::<Vec<_>>()
        .join("\n")
}

fn split_top_level_commas(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut in_comment = false;

    for ch in input.chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if in_double {
            cur.push(ch);
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            cur.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '#' => in_comment = true,
            '"' => {
                in_double = true;
                cur.push(ch);
            }
            '\'' => {
                in_single = true;
                cur.push(ch);
            }
            '[' => {
                bracket_depth += 1;
                cur.push(ch);
            }
            ']' => {
                bracket_depth -= 1;
                cur.push(ch);
            }
            '{' => {
                brace_depth += 1;
                cur.push(ch);
            }
            '}' => {
                brace_depth -= 1;
                cur.push(ch);
            }
            ',' if bracket_depth == 0 && brace_depth == 0 => {
                parts.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_toml_roundtrip() {
        let mut parsed = parse_toml(
            r#"
model = "old"
approval_policy = "on-request"

[model_providers.other]
name = "Other"
base_url = "https://other.example/v1"

[agents.subagent]
model = "legacy"
"#,
        )
        .unwrap();

        parsed.insert("model".into(), json!("cx/gpt-5.3-codex"));
        parsed.insert("model_provider".into(), json!("9router"));
        set_nested_section(
            &mut parsed,
            "model_providers.9router",
            json!({
                "name": "9Router",
                "base_url": "http://localhost:20128/v1",
                "wire_api": "responses",
                "http_headers": { "Authorization": "Bearer sk-abc" }
            }),
        );
        delete_nested_section(&mut parsed, "agents.subagent");
        set_nested_section(
            &mut parsed,
            "agents.default_subagent_model",
            json!("cx/gpt-5.3-codex"),
        );

        let serialized = stringify_toml(&parsed);
        assert!(serialized.contains("model_provider = \"9router\""));
        assert!(serialized.contains("[model_providers.9router]"));
        assert!(serialized.contains("Authorization = \"Bearer sk-abc\""));

        let reparsed = parse_toml(&serialized).unwrap();
        assert_eq!(
            reparsed["model_providers"]["9router"]["http_headers"]["Authorization"],
            "Bearer sk-abc"
        );
        assert_eq!(reparsed["model_providers"]["other"]["name"], "Other");
        assert_eq!(
            reparsed["agents"]["default_subagent_model"],
            "cx/gpt-5.3-codex"
        );
        assert!(reparsed["agents"].get("subagent").is_none());
    }

    #[test]
    fn inline_table_parsing() {
        let parsed = parse_toml(
            r#"
[model_providers.9router]
name = "9Router"
http_headers = { Authorization = "Bearer tok", "X-Test" = "1" }
"#,
        )
        .unwrap();
        assert_eq!(
            parsed["model_providers"]["9router"]["http_headers"]["Authorization"],
            "Bearer tok"
        );
        assert_eq!(
            parsed["model_providers"]["9router"]["http_headers"]["X-Test"],
            "1"
        );
    }

    #[test]
    fn flat_toml_deepseek() {
        let parsed = parse_flat_toml(
            "provider = \"openai\"\n\n[providers.openai]\nbase_url = \"http://localhost:20128/v1\"\napi_key = \"sk-1\"\nmodel = \"m\"\n",
        );
        assert_eq!(parsed["provider"], "openai");
        assert_eq!(
            parsed["providers.openai"]["base_url"],
            "http://localhost:20128/v1"
        );
    }
}
