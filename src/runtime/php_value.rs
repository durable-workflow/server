//! PHP's view of a decoded JSON request: `json_decode($body, true)` gives
//! ordered arrays whose canonical decimal string keys become integers, with
//! integers beyond int64 read as floats. Laravel's TrimStrings and
//! ConvertEmptyStringsToNull then rewrite every string. The history import
//! verifies, checks and stores exactly that document, so it keeps PHP's
//! order, key types and int/float distinction rather than serde's maps.
use super::laravel_validation::laravel_trim;

#[derive(Clone, Debug)]
pub(super) enum Php {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(PhpArray),
}

/// A PHP array key: a canonical decimal integer string is an integer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Key {
    Int(i64),
    Str(String),
}

impl Key {
    /// `ZEND_HANDLE_NUMERIC_STR`: `0` or an optionally negative decimal
    /// without leading zeros that fits in int64 is an integer key.
    pub(super) fn of(text: &str) -> Self {
        let digits = text.strip_prefix('-').unwrap_or(text);
        let canonical = text == "0"
            || (!digits.is_empty() && !digits.starts_with('0') && digits.bytes().all(|byte| byte.is_ascii_digit()));
        match canonical.then(|| text.parse::<i64>().ok()).flatten() {
            Some(number) => Self::Int(number),
            None => Self::Str(text.to_owned()),
        }
    }

    pub(super) fn text(&self) -> String {
        match self {
            Self::Int(number) => number.to_string(),
            Self::Str(text) => text.clone(),
        }
    }
}

/// An ordered PHP array.
#[derive(Clone, Debug, Default)]
pub(super) struct PhpArray(pub(super) Vec<(Key, Php)>);

impl PhpArray {
    pub(super) fn get(&self, key: &str) -> Option<&Php> {
        let key = Key::of(key);
        self.0.iter().find(|(candidate, _)| *candidate == key).map(|(_, value)| value)
    }

    pub(super) fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// `$array[$key] = $value`: an existing key keeps its position.
    pub(super) fn insert(&mut self, key: Key, value: Php) {
        match self.0.iter_mut().find(|(candidate, _)| *candidate == key) {
            Some((_, slot)) => *slot = value,
            None => self.0.push((key, value)),
        }
    }

    pub(super) fn remove(&mut self, key: &str) {
        let key = Key::of(key);
        self.0.retain(|(candidate, _)| *candidate != key);
    }

    /// `array_is_list`.
    pub(super) fn is_list(&self) -> bool {
        self.0.iter().enumerate().all(|(index, (key, _))| *key == Key::Int(index as i64))
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &Php> {
        self.0.iter().map(|(_, value)| value)
    }
}

impl Php {
    pub(super) fn array(&self) -> Option<&PhpArray> {
        match self {
            Self::Array(array) => Some(array),
            _ => None,
        }
    }

    pub(super) fn str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text),
            _ => None,
        }
    }

    /// `$value[$key] ?? null` for the named keys PHP code uses: a missing
    /// key, or a value that is not an array, reads as absent.
    pub(super) fn get(&self, key: &str) -> Option<&Php> {
        self.array().and_then(|array| array.get(key))
    }

    pub(super) fn at(&self, path: &[&str]) -> Option<&Php> {
        path.iter().try_fold(self, |value, key| value.get(key))
    }

    pub(super) fn is_array(&self) -> bool {
        matches!(self, Self::Array(_))
    }

    /// PHP's `(bool)` cast.
    pub(super) fn truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(flag) => *flag,
            Self::Int(number) => *number != 0,
            Self::Float(number) => *number != 0.0,
            Self::Str(text) => !(text.is_empty() || text == "0"),
            Self::Array(array) => !array.is_empty(),
        }
    }

    /// `get_debug_type`.
    pub(super) fn debug_type(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "string",
            Self::Array(_) => "array",
        }
    }

    /// Laravel's global TrimStrings and ConvertEmptyStringsToNull, applied to
    /// every string at any depth (no nested key is excepted).
    pub(super) fn normalize(&mut self) {
        match self {
            Self::Str(text) => {
                let trimmed = laravel_trim(text);
                if trimmed.is_empty() {
                    *self = Self::Null;
                } else if trimmed.len() != text.len() {
                    *text = trimmed.to_owned();
                }
            }
            Self::Array(array) => array.0.iter_mut().for_each(|(_, value)| value.normalize()),
            _ => {}
        }
    }

    /// PHP's `===`: the same type and value, arrays with the same keys in
    /// the same order.
    pub(super) fn identical(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Int(left), Self::Int(right)) => left == right,
            (Self::Float(left), Self::Float(right)) => left == right,
            (Self::Str(left), Self::Str(right)) => left == right,
            (Self::Array(left), Self::Array(right)) => {
                left.len() == right.len()
                    && left.0.iter().zip(&right.0).all(|((lk, lv), (rk, rv))| lk == rk && lv.identical(rv))
            }
            _ => false,
        }
    }

    /// `json_encode` with the given flags.
    pub(super) fn encode(&self, flags: Flags) -> String {
        let mut out = String::new();
        self.write(&mut out, flags);
        out
    }

    fn write(&self, out: &mut String, flags: Flags) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
            Self::Int(number) => out.push_str(&number.to_string()),
            Self::Float(number) => out.push_str(&float(*number, flags.zero_fraction)),
            Self::Str(text) => string(out, text, flags),
            Self::Array(array) if array.is_list() => {
                out.push('[');
                for (index, value) in array.values().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    value.write(out, flags);
                }
                out.push(']');
            }
            Self::Array(array) => {
                out.push('{');
                for (index, (key, value)) in array.0.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    string(out, &key.text(), flags);
                    out.push(':');
                    value.write(out, flags);
                }
                out.push('}');
            }
        }
    }

    /// `BundleIntegrityVerifier::canonicalize`: lists keep their order,
    /// other arrays are key-sorted as strings, recursively.
    pub(super) fn canonical(&self) -> Self {
        match self {
            Self::Array(array) if array.is_list() => {
                Self::Array(PhpArray(array.0.iter().map(|(key, value)| (key.clone(), value.canonical())).collect()))
            }
            Self::Array(array) => {
                let mut entries: Vec<(Key, Php)> =
                    array.0.iter().map(|(key, value)| (key.clone(), value.canonical())).collect();
                entries.sort_by(|(left, _), (right, _)| left.text().cmp(&right.text()));
                Self::Array(PhpArray(entries))
            }
            other => other.clone(),
        }
    }

    /// The document PHP stores and reads back for this value through a JSON
    /// column (`json_encode` without flags, then `json_decode`).
    pub(super) fn to_json(&self) -> serde_json::Value {
        serde_json::from_str(&self.encode(Flags::default())).unwrap_or(serde_json::Value::Null)
    }
}

/// `json_encode` options. The default escapes slashes and non-ASCII text
/// and prints integral floats without a fraction, as PHP does.
#[derive(Clone, Copy, Default)]
pub(super) struct Flags {
    pub(super) unescaped_slashes: bool,
    pub(super) unescaped_unicode: bool,
    pub(super) zero_fraction: bool,
}

/// `JSON_UNESCAPED_SLASHES | JSON_PRESERVE_ZERO_FRACTION`, the history
/// bundle's canonical encoding.
pub(super) const CANONICAL: Flags = Flags { unescaped_slashes: true, unescaped_unicode: false, zero_fraction: true };

/// PHP's float output under `serialize_precision = -1`: the shortest digits
/// that read back exactly, in fixed notation unless the decimal point falls
/// before four leading zeros or after fifteen digits; `.0` is added to an
/// integral fixed value only with JSON_PRESERVE_ZERO_FRACTION.
pub(super) fn float(value: f64, zero_fraction: bool) -> String {
    if value == 0.0 {
        let sign = if value.is_sign_negative() { "-" } else { "" };
        return format!("{sign}0{}", if zero_fraction { ".0" } else { "" });
    }
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits = mantissa.replace('.', "");
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let point = exponent + 1;
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if point < -3 || point > 15 {
        let mantissa = if digits.len() == 1 { format!("{digits}.0") } else { format!("{}.{}", &digits[..1], &digits[1..]) };
        format!("{sign}{mantissa}e{}{}", if exponent < 0 { '-' } else { '+' }, exponent.abs())
    } else if point <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-point) as usize))
    } else if digits.len() as i32 <= point {
        let fraction = if zero_fraction { ".0" } else { "" };
        format!("{sign}{digits}{}{fraction}", "0".repeat((point - digits.len() as i32) as usize))
    } else {
        format!("{sign}{}.{}", &digits[..point as usize], &digits[point as usize..])
    }
}

fn string(out: &mut String, text: &str, flags: Flags) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' if !flags.unescaped_slashes => out.push_str("\\/"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            // Line and paragraph separators stay escaped without
            // JSON_UNESCAPED_LINE_TERMINATORS.
            '\u{2028}' | '\u{2029}' => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch if (ch as u32) < 0x80 || flags.unescaped_unicode => out.push(ch),
            ch => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// `json_decode($text, true)` with PHP's number and key rules. Floats are
/// read with Rust's correctly rounded parser, as PHP's `zend_strtod` reads
/// them. `None` for text that is not one JSON document.
pub(super) fn decode(text: &[u8]) -> Option<Php> {
    let mut parser = Parser { bytes: text, at: 0, depth: 0 };
    let value = parser.value()?;
    parser.space();
    (parser.at == parser.bytes.len()).then_some(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn space(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &[u8], value: Php) -> Option<Php> {
        self.bytes[self.at..].starts_with(word).then(|| {
            self.at += word.len();
            value
        })
    }

    fn value(&mut self) -> Option<Php> {
        self.space();
        match *self.bytes.get(self.at)? {
            b'n' => self.literal(b"null", Php::Null),
            b't' => self.literal(b"true", Php::Bool(true)),
            b'f' => self.literal(b"false", Php::Bool(false)),
            b'"' => self.string().map(Php::Str),
            b'[' => self.nested(Self::json_list),
            b'{' => self.nested(Self::json_object),
            _ => self.number(),
        }
    }

    /// A JSON array as a PHP list, keys 0..n.
    fn json_list(parser: &mut Self) -> Option<PhpArray> {
        let mut array = PhpArray::default();
        parser.space();
        if parser.bytes.get(parser.at) == Some(&b']') {
            parser.at += 1;
            return Some(array);
        }
        loop {
            let value = parser.value()?;
            array.0.push((Key::Int(array.0.len() as i64), value));
            parser.space();
            match parser.bytes.get(parser.at)? {
                b',' => parser.at += 1,
                b']' => {
                    parser.at += 1;
                    return Some(array);
                }
                _ => return None,
            }
        }
    }

    /// A JSON object as a PHP array, keeping each key's first position.
    fn json_object(parser: &mut Self) -> Option<PhpArray> {
        let mut array = PhpArray::default();
        // Each key's position, so a large object parses in linear time.
        let mut positions: std::collections::HashMap<Key, usize> = std::collections::HashMap::new();
        parser.space();
        if parser.bytes.get(parser.at) == Some(&b'}') {
            parser.at += 1;
            return Some(array);
        }
        loop {
            parser.space();
            if parser.bytes.get(parser.at) != Some(&b'"') {
                return None;
            }
            let key = parser.string()?;
            parser.space();
            if parser.bytes.get(parser.at) != Some(&b':') {
                return None;
            }
            parser.at += 1;
            let value = parser.value()?;
            // A repeated key replaces the earlier value in place.
            let key = Key::of(&key);
            match positions.get(&key) {
                Some(&index) => array.0[index].1 = value,
                None => {
                    positions.insert(key.clone(), array.0.len());
                    array.0.push((key, value));
                }
            }
            parser.space();
            match parser.bytes.get(parser.at)? {
                b',' => parser.at += 1,
                b'}' => {
                    parser.at += 1;
                    return Some(array);
                }
                _ => return None,
            }
        }
    }

    /// PHP's default decoding depth is 512.
    fn nested(&mut self, body: impl FnOnce(&mut Self) -> Option<PhpArray>) -> Option<Php> {
        self.depth += 1;
        if self.depth > 512 {
            return None;
        }
        self.at += 1;
        let array = body(self)?;
        self.depth -= 1;
        Some(Php::Array(array))
    }

    fn number(&mut self) -> Option<Php> {
        let start = self.at;
        let digits = |parser: &mut Self| {
            let begin = parser.at;
            while parser.bytes.get(parser.at).is_some_and(u8::is_ascii_digit) {
                parser.at += 1;
            }
            parser.at > begin
        };
        if self.bytes.get(self.at) == Some(&b'-') {
            self.at += 1;
        }
        let first = *self.bytes.get(self.at)?;
        if first == b'0' {
            self.at += 1;
        } else if !digits(self) {
            return None;
        }
        let mut integral = true;
        if self.bytes.get(self.at) == Some(&b'.') {
            self.at += 1;
            integral = false;
            if !digits(self) {
                return None;
            }
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            integral = false;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !digits(self) {
                return None;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).ok()?;
        // An integer beyond int64 decodes as a float.
        if integral && let Ok(number) = text.parse::<i64>() {
            return Some(Php::Int(number));
        }
        text.parse::<f64>().ok().filter(|value| value.is_finite()).map(Php::Float)
    }

    fn hex(&mut self) -> Option<u32> {
        let text = std::str::from_utf8(self.bytes.get(self.at..self.at + 4)?).ok()?;
        self.at += 4;
        u32::from_str_radix(text, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let start = self.at;
            while !matches!(self.bytes.get(self.at), Some(b'"' | b'\\') | None) {
                if self.bytes[self.at] < 0x20 {
                    return None;
                }
                self.at += 1;
            }
            out.push_str(std::str::from_utf8(&self.bytes[start..self.at]).ok()?);
            match *self.bytes.get(self.at)? {
                b'"' => {
                    self.at += 1;
                    return Some(out);
                }
                _ => {
                    self.at += 1;
                    let escape = *self.bytes.get(self.at)?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let unit = self.hex()?;
                            let code = if (0xd800..0xdc00).contains(&unit) {
                                // A high surrogate needs its low half.
                                if self.bytes.get(self.at..self.at + 2) != Some(&b"\\u"[..]) {
                                    return None;
                                }
                                self.at += 2;
                                let low = self.hex()?;
                                if !(0xdc00..0xe000).contains(&low) {
                                    return None;
                                }
                                0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00)
                            } else if (0xdc00..0xe000).contains(&unit) {
                                return None;
                            } else {
                                unit
                            };
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
            }
        }
    }
}

/// Laravel's `$request->json()`: the body decoded as a PHP array (a scalar
/// body is cast to a one-element array), then normalized.
pub(super) fn request_body(bytes: &[u8]) -> PhpArray {
    let decoded = if bytes.iter().all(u8::is_ascii_whitespace) {
        Php::Array(PhpArray::default())
    } else {
        decode(bytes).unwrap_or(Php::Null)
    };
    let mut body = match decoded {
        Php::Array(array) => array,
        Php::Null => PhpArray::default(),
        scalar => PhpArray(vec![(Key::Int(0), scalar)]),
    };
    body.0.iter_mut().for_each(|(_, value)| value.normalize());
    body
}

/// PHP's `is_numeric` for a string: optional leading whitespace, a sign,
/// digits with an optional fraction and exponent, optional trailing
/// whitespace.
pub(super) fn numeric(text: &str) -> Option<f64> {
    let trimmed = text.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']).trim_end_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let body = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !digits(whole) || !digits(fraction) {
        return None;
    }
    if let Some(exponent) = exponent {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if exponent.is_empty() || !digits(exponent) {
            return None;
        }
    }
    trimmed.parse::<f64>().ok()
}

/// A numeric string as PHP's `is_numeric_string_ex` reads it: an integer
/// that fits, or a double, with `oflow` set (+1 or -1) for an integer-syntax
/// string beyond the 64-bit range.
#[derive(Clone, Copy)]
enum NumericString {
    Long(i64),
    Double { value: f64, oflow: i8 },
}

fn numeric_string(text: &str) -> Option<NumericString> {
    let value = numeric(text)?;
    let trimmed = text.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let integer_syntax = !trimmed.contains(['.', 'e', 'E']);
    if integer_syntax {
        if let Ok(whole) = trimmed.parse::<i64>() {
            return Some(NumericString::Long(whole));
        }
        return Some(NumericString::Double { value, oflow: if trimmed.starts_with('-') { -1 } else { 1 } });
    }
    Some(NumericString::Double { value, oflow: 0 })
}

/// PHP 8's `zendi_smart_str_equals`: numeric strings compare as numbers,
/// except that two integers overflowing to the same side, or two equal
/// infinities, compare as text; any other pair compares as text.
fn smart_str_equals(left: &str, right: &str) -> bool {
    let (Some(a), Some(b)) = (numeric_string(left), numeric_string(right)) else {
        return left == right;
    };
    match (a, b) {
        (NumericString::Long(a), NumericString::Long(b)) => a == b,
        (NumericString::Double { value: a, oflow: oa }, NumericString::Double { value: b, oflow: ob }) => {
            if (oa != 0 && oa == ob && a - b == 0.0) || (a == b && !a.is_finite()) {
                left == right
            } else {
                a == b
            }
        }
        (NumericString::Long(whole), NumericString::Double { value, oflow })
        | (NumericString::Double { value, oflow }, NumericString::Long(whole)) => oflow == 0 && whole as f64 == value,
    }
}

/// PHP 8's `==` between two decoded JSON values, as `in_array` uses it by
/// default: a boolean compares by truthiness, null equals the empty and the
/// zero values, an integer against a numeric string compares as integers
/// when the string is one, numeric strings compare as `smart_str_equals`
/// does, other strings compare exactly, and arrays compare key by key.
pub(crate) fn loose_eq(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    use serde_json::Value;
    fn truthy(value: &Value) -> bool {
        match value {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
            Value::String(text) => !text.is_empty() && text != "0",
            Value::Array(items) => !items.is_empty(),
            Value::Object(fields) => !fields.is_empty(),
        }
    }
    fn entries(value: &Value) -> Option<Vec<(String, &Value)>> {
        match value {
            Value::Array(items) => Some(items.iter().enumerate().map(|(index, item)| (index.to_string(), item)).collect()),
            Value::Object(fields) => Some(fields.iter().map(|(key, item)| (key.clone(), item)).collect()),
            _ => None,
        }
    }
    match (left, right) {
        (Value::Bool(flag), other) | (other, Value::Bool(flag)) => *flag == truthy(other),
        (Value::Null, other) | (other, Value::Null) => !truthy(other) && !matches!(other, Value::String(text) if text == "0"),
        (Value::Number(a), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
            (Some(a), Some(b)) => a == b,
            _ => a.as_f64() == b.as_f64(),
        },
        // `compare_longs_to_string` and `compare_doubles_to_string`.
        (Value::Number(number), Value::String(text)) | (Value::String(text), Value::Number(number)) => {
            match (number.as_i64(), numeric_string(text)) {
                (Some(whole), Some(NumericString::Long(other))) => whole == other,
                (Some(whole), Some(NumericString::Double { value, .. })) => whole as f64 == value,
                (None, Some(NumericString::Long(other))) => number.as_f64() == Some(other as f64),
                (None, Some(NumericString::Double { value, .. })) => number.as_f64() == Some(value),
                (_, None) => match number.as_i64() {
                    Some(whole) => whole.to_string() == *text,
                    None => float(number.as_f64().unwrap_or_default(), false) == *text,
                },
            }
        }
        (Value::String(a), Value::String(b)) => smart_str_equals(a, b),
        (Value::Array(_) | Value::Object(_), Value::Array(_) | Value::Object(_)) => {
            let (a, b) = (entries(left).unwrap_or_default(), entries(right).unwrap_or_default());
            a.len() == b.len()
                && a.iter().all(|(key, item)| b.iter().any(|(other, value)| other == key && loose_eq(item, value)))
        }
        _ => false,
    }
}

/// PHP's `(int)` cast of a numeric string.
pub(super) fn int_cast(text: &str) -> Option<i64> {
    let value = numeric(text)?;
    let trimmed = text.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    if let Ok(number) = trimmed.strip_prefix('+').unwrap_or(trimmed).parse::<i64>() {
        return Some(number);
    }
    // A string past the integer range is a double, which PHP 8 casts with
    // `zend_dval_to_lval_cap`: infinity is 0, a value outside
    // [-2^63, 2^63) saturates, and the rest truncates.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    Some(if !value.is_finite() {
        0
    } else if value >= LIMIT {
        i64::MAX
    } else if value < -LIMIT {
        i64::MIN
    } else {
        value.trunc() as i64
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn loose_eq_follows_php_8() {
        use serde_json::json;
        for (a, b, equal) in [
            (json!(true), json!("workflow"), true), (json!(true), json!(""), false), (json!(false), json!("0"), true),
            (json!(null), json!(""), true), (json!(null), json!(0), true), (json!(null), json!("0"), false), (json!(null), json!([]), true),
            (json!(1), json!("1"), true), (json!(1), json!("01"), true), (json!(1), json!("1e0"), true), (json!(0), json!("a"), false),
            (json!("1"), json!("01"), true), (json!("abc"), json!("ABC"), false), (json!("1e3"), json!("1000"), true),
            (json!(1.5), json!(1.5), true), (json!(1), json!(1.0), true),
            (json!([1, 2]), json!(["1", "2"]), true), (json!([1, 2]), json!([2, 1]), false), (json!({"a": 1}), json!({"a": "1"}), true),
            (json!("workflow"), json!("update_validation"), false), (json!([]), json!(0), false),
            (json!("9007199254740992"), json!("9007199254740993"), false), (json!(9007199254740992_i64), json!("9007199254740993"), false),
            (json!("9223372036854775808"), json!("9223372036854775809"), false),
            (json!("18446744073709551615"), json!("18446744073709551616"), false), (json!("1e9999"), json!("2e9999"), false),
            (json!("9007199254740992e0"), json!("9007199254740993e0"), true), (json!("9223372036854775808"), json!("9223372036854775808"), true),
            (json!("10"), json!("1e1"), true), (json!(" 1"), json!("1"), true),
        ] {
            assert_eq!(loose_eq(&a, &b), equal, "{a} == {b}");
            assert_eq!(loose_eq(&b, &a), equal, "{b} == {a}");
        }
    }

    use super::*;

    fn decode(text: &str) -> Php {
        super::decode(text.as_bytes()).unwrap()
    }

    #[test]
    fn decoding_keeps_php_key_types_order_and_numbers() {
        let value = decode(r#"{"b":1,"0":2,"a":{"x":1},"b":3,"01":4,"-0":5,"-7":6,"big":18446744073709551615}"#);
        let array = value.array().unwrap();
        let keys: Vec<Key> = array.0.iter().map(|(key, _)| key.clone()).collect();
        assert_eq!(keys, [Key::Str("b".into()), Key::Int(0), Key::Str("a".into()), Key::Str("01".into()),
            Key::Str("-0".into()), Key::Int(-7), Key::Str("big".into())]);
        assert!(matches!(array.get("b"), Some(Php::Int(3))));
        assert!(matches!(array.get("big"), Some(Php::Float(_))));
        assert!(decode("[1,2]").array().unwrap().is_list());
        assert!(decode(r#"{"0":1,"1":2}"#).array().unwrap().is_list());
        assert!(!decode(r#"{"1":1,"0":2}"#).array().unwrap().is_list());
    }

    #[test]
    fn canonical_encoding_matches_php() {
        // Published PHP printed {"k":"\u03bb/\u00e9","f":1.0,...} for these values under
        // JSON_UNESCAPED_SLASHES | JSON_PRESERVE_ZERO_FRACTION, keys in insertion order
        // (canonicalization sorts them).
        let value = decode(r#"{"k":"λ/é","f":1.0,"e":1e25,"o":{},"n":["a","b"],"big":18446744073709551615}"#);
        assert_eq!(value.encode(CANONICAL),
            r#"{"k":"\u03bb/\u00e9","f":1.0,"e":1.0e+25,"o":[],"n":["a","b"],"big":1.8446744073709552e+19}"#);
        assert_eq!(value.canonical().encode(CANONICAL),
            r#"{"big":1.8446744073709552e+19,"e":1.0e+25,"f":1.0,"k":"\u03bb/\u00e9","n":["a","b"],"o":[]}"#);
        // Sorted keys 0..n-1 encode as a list; string order puts "10" first.
        assert_eq!(decode(r#"{"1":"a","0":"b"}"#).canonical().encode(CANONICAL), r#"["b","a"]"#);
        assert_eq!(decode(r#"{"x":{"2":1,"10":2}}"#).canonical().encode(CANONICAL), r#"{"x":{"10":2,"2":1}}"#);
        // Published PHP printed "a\/b\u0001\u2028\ud83d\ude00" for this value.
        assert_eq!(decode(r#""a/b\u0001\u2028\ud83d\ude00""#).encode(Flags::default()), r#""a\/b\u0001\u2028\ud83d\ude00""#);
        assert_eq!(float(1.0, false), "1");
        assert_eq!(float(-0.0, true), "-0.0");
        assert_eq!(float(0.1, false), "0.1");
        assert_eq!(float(1e-7, false), "1.0e-7");
    }

    #[test]
    fn requests_are_normalized_like_laravel() {
        let body = request_body(br#"{"a":"  x  ","b":"   ","c":["",{"d":"\u00a0y"}],"e":5}"#);
        assert_eq!(Php::Array(body).encode(Flags::default()), r#"{"a":"x","b":null,"c":[null,{"d":"y"}],"e":5}"#);
        assert_eq!(Php::Array(request_body(b"\"x\"")).encode(Flags::default()), r#"["x"]"#);
        assert!(request_body(b"null").is_empty());
        assert!(Php::Int(1).identical(&Php::Int(1)) && !Php::Int(1).identical(&Php::Float(1.0)));
        assert!(!decode(r#"{"a":1,"b":2}"#).identical(&decode(r#"{"b":2,"a":1}"#)));
        assert_eq!(numeric(" 12 "), Some(12.0));
        assert_eq!(numeric("1e3"), Some(1000.0));
        assert_eq!(numeric("1e"), None);
        assert_eq!(numeric("."), None);
        assert_eq!(int_cast("12.9"), Some(12));
        // PHP 8.3's `(int)` of these numeric strings.
        for (text, expected) in [
            ("9200000000000000000.0", Some(9_200_000_000_000_000_000)),
            ("1e30", Some(i64::MAX)),
            ("9223372036854775807", Some(i64::MAX)),
            ("9223372036854775808", Some(i64::MAX)),
            ("-9223372036854775808", Some(i64::MIN)),
            ("-9223372036854775809", Some(i64::MIN)),
            ("-1e30", Some(i64::MIN)),
            ("1e999", Some(0)),
            (" -2.9 ", Some(-2)),
            ("1x", None),
        ] {
            assert_eq!(int_cast(text), expected, "{text}");
        }
    }

    #[test]
    fn fuzz_php_json_decode_canonical_and_loose_eq_never_panic() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
                &slice[(self.next() as usize) % slice.len()]
            }
        }
        let frags = [
            "{", "}", "[", "]", ":", ",", "\"a\"", "\"0\"", "\"-0\"", "\"01\"",
            "\"\\u0000\"", "\"\\ud83d\\ude00\"", "\"\\ud800\"", "\"€\"", "\"😀\"",
            "1", "-1", "0", "1.0", "-0.0", "1e30", "1e999", "9223372036854775808",
            "-9223372036854775809", "true", "false", "null", " ", "\\", "\"",
        ];
        let mut rng = Rng(0x7068_705f_6675_7a7a);
        for _ in 0..2000 {
            let count = 1 + (rng.next() as usize % 16);
            let mut raw = String::new();
            for _ in 0..count {
                raw.push_str(rng.pick(&frags));
            }
            if let Some(val) = super::decode(raw.as_bytes()) {
                let encoded = val.encode(CANONICAL);
                let canon = val.canonical();
                let canon_enc = canon.encode(CANONICAL);
                let reparsed = super::decode(canon_enc.as_bytes()).expect("canonical output must re-decode");
                assert_eq!(reparsed.canonical().encode(CANONICAL), canon_enc, "canon drift for {raw:?} ({encoded})");
                assert!(val.identical(&val));
            }
            let _ = request_body(raw.as_bytes());
            let _ = numeric(&raw);
            let _ = int_cast(&raw);
        }
        let samples = [
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!(false),
            serde_json::json!(0),
            serde_json::json!(1),
            serde_json::json!(-1),
            serde_json::json!(1.0),
            serde_json::json!(1.5),
            serde_json::json!(""),
            serde_json::json!("0"),
            serde_json::json!("1"),
            serde_json::json!("01"),
            serde_json::json!("1e0"),
            serde_json::json!(" 1 "),
            serde_json::json!("€"),
            serde_json::json!("9007199254740993"),
            serde_json::json!(9_007_199_254_740_993_i64),
            serde_json::json!([]),
            serde_json::json!([1, "2"]),
            serde_json::json!({"0": "1", "1": 2}),
        ];
        for a in &samples {
            for b in &samples {
                assert_eq!(loose_eq(a, b), loose_eq(b, a), "loose_eq asymmetry: {a} vs {b}");
            }
        }
    }
}
