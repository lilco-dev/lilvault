use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_AST_NODES: usize = 512;
const MAX_EVAL_STEPS: usize = 10_000;
const MAX_STRING_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub enum Expr {
    Literal(Value),
    Name(String),
    Unary(Unary, Box<Expr>),
    Binary(Binary, Box<Expr>, Box<Expr>),
    Access(Box<Expr>, Access),
    Call(Box<Expr>, Vec<Expr>),
}

#[derive(Clone, Copy, Debug)]
pub enum Unary {
    Not,
    Negate,
}

#[derive(Clone, Copy, Debug)]
pub enum Binary {
    Or,
    And,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}

#[derive(Clone, Debug)]
pub enum Access {
    Member(String),
    Index(Box<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Name(String),
    String(String),
    Number(Number),
    True,
    False,
    Null,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Comma,
    Bang,
    Minus,
    Plus,
    Star,
    Slash,
    Percent,
    EqualEqual,
    BangEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    AndAnd,
    OrOr,
    End,
}

pub fn parse(input: &str) -> Result<Expr, String> {
    let mut parser = Parser {
        tokens: lex(input)?,
        at: 0,
        nodes: 0,
    };
    let expression = parser.expression(0)?;
    if parser.peek() != &Token::End {
        return Err("unexpected trailing expression input".into());
    }
    Ok(expression)
}

pub fn unsupported(expression: &Expr, features: &mut std::collections::BTreeSet<String>) {
    match expression {
        Expr::Literal(_) | Expr::Name(_) => {}
        Expr::Unary(_, expression) => unsupported(expression, features),
        Expr::Binary(_, left, right) => {
            unsupported(left, features);
            unsupported(right, features);
        }
        Expr::Access(target, Access::Index(index)) => {
            unsupported(target, features);
            unsupported(index, features);
        }
        Expr::Access(target, Access::Member(_)) => unsupported(target, features),
        Expr::Call(callee, arguments) => {
            match &**callee {
                Expr::Name(name)
                    if !matches!(name.as_str(), "if" | "list" | "number" | "string") =>
                {
                    features.insert(format!("function:{name}"));
                }
                Expr::Access(_, Access::Member(name))
                    if !matches!(
                        name.as_str(),
                        "hasTag"
                            | "inFolder"
                            | "hasLink"
                            | "isEmpty"
                            | "contains"
                            | "lower"
                            | "upper"
                            | "trim"
                            | "floor"
                            | "round"
                            | "startsWith"
                            | "endsWith"
                    ) =>
                {
                    features.insert(format!("method:{name}"));
                }
                _ => {}
            }
            unsupported(callee, features);
            for argument in arguments {
                unsupported(argument, features);
            }
        }
    }
}

pub fn formula_references(expression: &Expr, references: &mut std::collections::BTreeSet<String>) {
    match expression {
        Expr::Literal(_) | Expr::Name(_) => {}
        Expr::Unary(_, expression) => formula_references(expression, references),
        Expr::Binary(_, left, right) => {
            formula_references(left, references);
            formula_references(right, references);
        }
        Expr::Access(target, Access::Member(name)) => {
            if matches!(&**target, Expr::Name(namespace) if namespace == "formula") {
                references.insert(name.clone());
            }
            formula_references(target, references);
        }
        Expr::Access(target, Access::Index(index)) => {
            formula_references(target, references);
            formula_references(index, references);
        }
        Expr::Call(callee, arguments) => {
            formula_references(callee, references);
            for argument in arguments {
                formula_references(argument, references);
            }
        }
    }
}

fn lex(input: &str) -> Result<Vec<Token>, String> {
    let chars = input.char_indices().collect::<Vec<_>>();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let (start, ch) = chars[at];
        if ch.is_whitespace() {
            at += 1;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            at += 1;
            while at < chars.len()
                && (chars[at].1.is_ascii_alphanumeric()
                    || chars[at].1 == '_'
                    || chars[at].1 == '-'
                        && chars
                            .get(at + 1)
                            .is_some_and(|(_, next)| next.is_ascii_alphabetic() || *next == '_'))
            {
                at += 1;
            }
            let end = chars.get(at).map_or(input.len(), |(index, _)| *index);
            tokens.push(match &input[start..end] {
                "true" => Token::True,
                "false" => Token::False,
                "null" => Token::Null,
                name => Token::Name(name.to_owned()),
            });
            continue;
        }
        if ch.is_ascii_digit() {
            at += 1;
            while at < chars.len() && chars[at].1.is_ascii_digit() {
                at += 1;
            }
            if at < chars.len() && chars[at].1 == '.' {
                at += 1;
                while at < chars.len() && chars[at].1.is_ascii_digit() {
                    at += 1;
                }
            }
            if at < chars.len() && matches!(chars[at].1, 'e' | 'E') {
                at += 1;
                if at < chars.len() && matches!(chars[at].1, '+' | '-') {
                    at += 1;
                }
                let exponent = at;
                while at < chars.len() && chars[at].1.is_ascii_digit() {
                    at += 1;
                }
                if exponent == at {
                    return Err("invalid number".into());
                }
            }
            let end = chars.get(at).map_or(input.len(), |(index, _)| *index);
            let raw = &input[start..end];
            let value = if raw.contains(['.', 'e', 'E']) {
                raw.parse::<f64>()
                    .ok()
                    .and_then(Number::from_f64)
                    .ok_or_else(|| "invalid number".to_owned())?
            } else {
                raw.parse::<u64>()
                    .map(Number::from)
                    .map_err(|_| "invalid number".to_owned())?
            };
            tokens.push(Token::Number(value));
            continue;
        }
        if matches!(ch, '\'' | '"') {
            let quote = ch;
            let mut value = String::new();
            at += 1;
            let mut closed = false;
            while at < chars.len() {
                let (_, current) = chars[at];
                at += 1;
                if current == quote {
                    closed = true;
                    break;
                }
                if current == '\\' {
                    let Some((_, escaped)) = chars.get(at).copied() else {
                        return Err("unterminated string".into());
                    };
                    at += 1;
                    value.push(match escaped {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        '\\' => '\\',
                        '\'' => '\'',
                        '"' => '"',
                        other => other,
                    });
                } else {
                    value.push(current);
                }
            }
            if !closed {
                return Err("unterminated string".into());
            }
            tokens.push(Token::String(value));
            continue;
        }
        let next = chars.get(at + 1).map(|(_, ch)| *ch);
        let (token, width) = match (ch, next) {
            ('=', Some('=')) => (Token::EqualEqual, 2),
            ('!', Some('=')) => (Token::BangEqual, 2),
            ('<', Some('=')) => (Token::LessEqual, 2),
            ('>', Some('=')) => (Token::GreaterEqual, 2),
            ('&', Some('&')) => (Token::AndAnd, 2),
            ('|', Some('|')) => (Token::OrOr, 2),
            ('(', _) => (Token::LParen, 1),
            (')', _) => (Token::RParen, 1),
            ('[', _) => (Token::LBracket, 1),
            (']', _) => (Token::RBracket, 1),
            ('.', _) => (Token::Dot, 1),
            (',', _) => (Token::Comma, 1),
            ('!', _) => (Token::Bang, 1),
            ('-', _) => (Token::Minus, 1),
            ('+', _) => (Token::Plus, 1),
            ('*', _) => (Token::Star, 1),
            ('/', _) => (Token::Slash, 1),
            ('%', _) => (Token::Percent, 1),
            ('<', _) => (Token::Less, 1),
            ('>', _) => (Token::Greater, 1),
            _ => return Err(format!("unsupported character {ch:?}")),
        };
        tokens.push(token);
        at += width;
    }
    tokens.push(Token::End);
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    nodes: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.at]
    }

    fn take(&mut self) -> Token {
        let token = self.tokens[self.at].clone();
        self.at += 1;
        token
    }

    fn node(&mut self, expr: Expr) -> Result<Expr, String> {
        self.nodes += 1;
        if self.nodes > MAX_AST_NODES {
            Err("expression is too complex".into())
        } else {
            Ok(expr)
        }
    }

    fn expression(&mut self, minimum: u8) -> Result<Expr, String> {
        let mut left = match self.take() {
            Token::Bang => {
                let expression = self.expression(7)?;
                self.node(Expr::Unary(Unary::Not, Box::new(expression)))?
            }
            Token::Minus => {
                let expression = self.expression(7)?;
                self.node(Expr::Unary(Unary::Negate, Box::new(expression)))?
            }
            Token::LParen => {
                let expression = self.expression(0)?;
                if self.take() != Token::RParen {
                    return Err("missing closing parenthesis".into());
                }
                expression
            }
            Token::Name(name) => self.node(Expr::Name(name))?,
            Token::String(value) => self.node(Expr::Literal(Value::String(value)))?,
            Token::Number(value) => self.node(Expr::Literal(Value::Number(value)))?,
            Token::True => self.node(Expr::Literal(Value::Bool(true)))?,
            Token::False => self.node(Expr::Literal(Value::Bool(false)))?,
            Token::Null => self.node(Expr::Literal(Value::Null))?,
            _ => return Err("expected expression".into()),
        };
        loop {
            left = match self.peek() {
                Token::Dot => {
                    self.take();
                    let Token::Name(name) = self.take() else {
                        return Err("expected member name".into());
                    };
                    self.node(Expr::Access(Box::new(left), Access::Member(name)))?
                }
                Token::LBracket => {
                    self.take();
                    let index = self.expression(0)?;
                    if self.take() != Token::RBracket {
                        return Err("missing closing bracket".into());
                    }
                    self.node(Expr::Access(Box::new(left), Access::Index(Box::new(index))))?
                }
                Token::LParen => {
                    self.take();
                    let mut arguments = Vec::new();
                    if self.peek() != &Token::RParen {
                        loop {
                            arguments.push(self.expression(0)?);
                            if self.peek() != &Token::Comma {
                                break;
                            }
                            self.take();
                        }
                    }
                    if self.take() != Token::RParen {
                        return Err("missing closing parenthesis".into());
                    }
                    self.node(Expr::Call(Box::new(left), arguments))?
                }
                token => {
                    let Some((precedence, operator)) = binary(token) else {
                        break;
                    };
                    if precedence < minimum {
                        break;
                    }
                    self.take();
                    let right = self.expression(precedence + 1)?;
                    self.node(Expr::Binary(operator, Box::new(left), Box::new(right)))?
                }
            };
        }
        Ok(left)
    }
}

fn binary(token: &Token) -> Option<(u8, Binary)> {
    Some(match token {
        Token::OrOr => (1, Binary::Or),
        Token::AndAnd => (2, Binary::And),
        Token::EqualEqual => (3, Binary::Equal),
        Token::BangEqual => (3, Binary::NotEqual),
        Token::Less => (4, Binary::Less),
        Token::LessEqual => (4, Binary::LessEqual),
        Token::Greater => (4, Binary::Greater),
        Token::GreaterEqual => (4, Binary::GreaterEqual),
        Token::Plus => (5, Binary::Add),
        Token::Minus => (5, Binary::Subtract),
        Token::Star => (6, Binary::Multiply),
        Token::Slash => (6, Binary::Divide),
        Token::Percent => (6, Binary::Remainder),
        _ => return None,
    })
}

pub struct Evaluator<'a> {
    properties: &'a Map<String, Value>,
    file: &'a Map<String, Value>,
    formulas: &'a BTreeMap<String, Result<Expr, String>>,
    cache: HashMap<String, Value>,
    stack: HashSet<String>,
    steps: usize,
    unsupported: &'a mut HashSet<String>,
}

impl<'a> Evaluator<'a> {
    pub fn new(
        properties: &'a Map<String, Value>,
        file: &'a Map<String, Value>,
        formulas: &'a BTreeMap<String, Result<Expr, String>>,
        unsupported: &'a mut HashSet<String>,
    ) -> Self {
        Self {
            properties,
            file,
            formulas,
            cache: HashMap::new(),
            stack: HashSet::new(),
            steps: 0,
            unsupported,
        }
    }

    #[cfg(test)]
    pub fn evaluate(&mut self, expression: &Expr) -> Value {
        self.eval(expression).unwrap_or(Value::Null)
    }

    pub fn matches(&mut self, expression: &Expr) -> bool {
        self.eval(expression).is_ok_and(|value| truthy(&value))
    }

    pub fn report(&mut self, feature: impl Into<String>) {
        self.unsupported.insert(feature.into());
    }

    pub fn formula(&mut self, name: &str) -> Value {
        if let Some(value) = self.cache.get(name) {
            return value.clone();
        }
        if !self.stack.insert(name.to_owned()) {
            self.unsupported.insert(format!("formula.{name}:cycle"));
            return Value::Null;
        }
        let value = match self.formulas.get(name) {
            Some(Ok(expression)) => self.eval(expression).unwrap_or_else(|error| {
                self.unsupported.insert(format!("formula.{name}:{error}"));
                Value::Null
            }),
            Some(Err(_)) => {
                self.unsupported.insert(format!("formula.{name}:syntax"));
                Value::Null
            }
            None => {
                self.unsupported.insert(format!("formula.{name}:missing"));
                Value::Null
            }
        };
        self.stack.remove(name);
        self.cache.insert(name.to_owned(), value.clone());
        value
    }

    fn step(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_EVAL_STEPS {
            Err("step-limit".into())
        } else {
            Ok(())
        }
    }

    fn eval(&mut self, expression: &Expr) -> Result<Value, String> {
        self.step()?;
        match expression {
            Expr::Literal(value) => Ok(value.clone()),
            Expr::Name(name) => Ok(match name.as_str() {
                "note" => Value::Object(self.properties.clone()),
                "file" => Value::Object(self.file.clone()),
                _ => self.properties.get(name).cloned().unwrap_or(Value::Null),
            }),
            Expr::Unary(operator, expression) => {
                let value = self.eval(expression)?;
                Ok(match operator {
                    Unary::Not => Value::Bool(!truthy(&value)),
                    Unary::Negate => number(-numeric(&value).unwrap_or(0.0)),
                })
            }
            Expr::Binary(Binary::And, left, right) => {
                let left = self.eval(left)?;
                Ok(Value::Bool(truthy(&left) && truthy(&self.eval(right)?)))
            }
            Expr::Binary(Binary::Or, left, right) => {
                let left = self.eval(left)?;
                Ok(Value::Bool(truthy(&left) || truthy(&self.eval(right)?)))
            }
            Expr::Binary(operator, left, right) => {
                let left = self.eval(left)?;
                let right = self.eval(right)?;
                self.binary(*operator, left, right)
            }
            Expr::Access(target, Access::Member(name)) => {
                if matches!(&**target, Expr::Name(namespace) if namespace == "formula") {
                    return Ok(self.formula(name));
                }
                let value = self.eval(target)?;
                Ok(access(&value, &Value::String(name.clone())))
            }
            Expr::Access(target, Access::Index(index)) => {
                let value = self.eval(target)?;
                let index = self.eval(index)?;
                Ok(access(&value, &index))
            }
            Expr::Call(callee, arguments) => self.call(callee, arguments),
        }
    }

    fn binary(&mut self, operator: Binary, left: Value, right: Value) -> Result<Value, String> {
        Ok(match operator {
            Binary::Equal => Value::Bool(equal(&left, &right)),
            Binary::NotEqual => Value::Bool(!equal(&left, &right)),
            Binary::Less | Binary::LessEqual | Binary::Greater | Binary::GreaterEqual => {
                let ordering = compare(&left, &right);
                Value::Bool(matches!(
                    (operator, ordering),
                    (Binary::Less, Some(std::cmp::Ordering::Less))
                        | (
                            Binary::LessEqual,
                            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                        )
                        | (Binary::Greater, Some(std::cmp::Ordering::Greater))
                        | (
                            Binary::GreaterEqual,
                            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                        )
                ))
            }
            Binary::Add if left.is_string() || right.is_string() => {
                let joined = format!("{}{}", stringify(&left), stringify(&right));
                if joined.len() > MAX_STRING_BYTES {
                    return Err("string-limit".into());
                }
                Value::String(joined)
            }
            Binary::Add => number(numeric(&left).unwrap_or(0.0) + numeric(&right).unwrap_or(0.0)),
            Binary::Subtract => {
                number(numeric(&left).unwrap_or(0.0) - numeric(&right).unwrap_or(0.0))
            }
            Binary::Multiply => {
                number(numeric(&left).unwrap_or(0.0) * numeric(&right).unwrap_or(0.0))
            }
            Binary::Divide => {
                let divisor = numeric(&right).unwrap_or(0.0);
                if divisor == 0.0 {
                    Value::Null
                } else {
                    number(numeric(&left).unwrap_or(0.0) / divisor)
                }
            }
            Binary::Remainder => {
                let divisor = numeric(&right).unwrap_or(0.0);
                if divisor == 0.0 {
                    Value::Null
                } else {
                    number(numeric(&left).unwrap_or(0.0) % divisor)
                }
            }
            Binary::And | Binary::Or => unreachable!(),
        })
    }

    fn call(&mut self, callee: &Expr, arguments: &[Expr]) -> Result<Value, String> {
        if let Expr::Name(name) = callee {
            if name == "if" {
                if arguments.len() != 3 {
                    return Err("if-arity".into());
                }
                return if truthy(&self.eval(&arguments[0])?) {
                    self.eval(&arguments[1])
                } else {
                    self.eval(&arguments[2])
                };
            }
            let values = arguments
                .iter()
                .map(|argument| self.eval(argument))
                .collect::<Result<Vec<_>, _>>()?;
            return match (name.as_str(), values.as_slice()) {
                ("list", [Value::Array(values)]) => Ok(Value::Array(values.clone())),
                ("list", [value]) => Ok(Value::Array(vec![value.clone()])),
                ("number", [value]) => Ok(numeric(value).map(number).unwrap_or(Value::Null)),
                ("string", [value]) => Ok(Value::String(stringify(value))),
                _ => {
                    self.unsupported.insert(format!("function:{name}"));
                    Ok(Value::Null)
                }
            };
        }
        let Expr::Access(target, Access::Member(name)) = callee else {
            return Err("unsupported-call".into());
        };
        let receiver = self.eval(target)?;
        let values = arguments
            .iter()
            .map(|argument| self.eval(argument))
            .collect::<Result<Vec<_>, _>>()?;
        if matches!(&**target, Expr::Name(namespace) if namespace == "file") {
            return Ok(match (name.as_str(), values.as_slice()) {
                ("hasTag", [Value::String(tag)]) => Value::Bool(array_contains(
                    self.file.get("tags"),
                    &Value::String(tag.trim_start_matches('#').to_owned()),
                )),
                ("hasLink", [Value::String(link)]) => Value::Bool(array_contains(
                    self.file.get("links"),
                    &Value::String(link.clone()),
                )),
                ("inFolder", [Value::String(folder)]) => {
                    let actual = self
                        .file
                        .get("folder")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Value::Bool(actual == folder || actual.starts_with(&format!("{folder}/")))
                }
                _ => {
                    self.unsupported.insert(format!("method:file.{name}"));
                    Value::Null
                }
            });
        }
        Ok(match (name.as_str(), values.as_slice()) {
            ("isEmpty", []) => Value::Bool(empty(&receiver)),
            ("contains", [needle]) => Value::Bool(match &receiver {
                Value::String(value) => {
                    needle.as_str().is_some_and(|needle| value.contains(needle))
                }
                Value::Array(values) => values.contains(needle),
                Value::Object(values) => needle
                    .as_str()
                    .is_some_and(|needle| values.contains_key(needle)),
                _ => false,
            }),
            ("lower", []) => Value::String(stringify(&receiver).to_lowercase()),
            ("upper", []) => Value::String(stringify(&receiver).to_uppercase()),
            ("trim", []) => Value::String(stringify(&receiver).trim().to_owned()),
            ("floor", []) => numeric(&receiver)
                .map(|value| number(value.floor()))
                .unwrap_or(Value::Null),
            ("round", []) => numeric(&receiver)
                .map(|value| number(value.round()))
                .unwrap_or(Value::Null),
            ("round", [places]) => {
                let places = numeric(places).unwrap_or(0.0).clamp(0.0, 12.0) as i32;
                let factor = 10_f64.powi(places);
                numeric(&receiver)
                    .map(|value| number((value * factor).round() / factor))
                    .unwrap_or(Value::Null)
            }
            ("startsWith", [Value::String(prefix)]) => {
                Value::Bool(stringify(&receiver).starts_with(prefix))
            }
            ("endsWith", [Value::String(suffix)]) => {
                Value::Bool(stringify(&receiver).ends_with(suffix))
            }
            _ => {
                self.unsupported.insert(format!("method:{name}"));
                Value::Null
            }
        })
    }
}

fn access(value: &Value, index: &Value) -> Value {
    match (value, index) {
        (Value::Object(values), Value::String(key)) if key == "length" => {
            number(values.len() as f64)
        }
        (Value::Object(values), Value::String(key)) => {
            values.get(key).cloned().unwrap_or(Value::Null)
        }
        (Value::Array(values), Value::Number(index)) => {
            let Some(index) = index.as_i64().or_else(|| {
                index
                    .as_f64()
                    .filter(|value| value.fract() == 0.0)
                    .map(|value| value as i64)
            }) else {
                return Value::Null;
            };
            let index = if index < 0 {
                values.len() as i64 + index
            } else {
                index
            };
            usize::try_from(index)
                .ok()
                .and_then(|index| values.get(index))
                .cloned()
                .unwrap_or(Value::Null)
        }
        (Value::String(value), Value::String(key)) if key == "length" => {
            number(value.chars().count() as f64)
        }
        (Value::Array(values), Value::String(key)) if key == "length" => {
            number(values.len() as f64)
        }
        _ => Value::Null,
    }
}

fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        _ => left == right,
    }
}

fn compare(left: &Value, right: &Value) -> Option<std::cmp::Ordering> {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64()?.partial_cmp(&right.as_f64()?),
        (Value::String(left), Value::String(right)) => Some(left.cmp(right)),
        (Value::Bool(left), Value::Bool(right)) => Some(left.cmp(right)),
        _ => None,
    }
}

fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Number(value) => value.as_f64(),
        Value::String(value) => value.parse().ok(),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn number(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

fn stringify(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(value) => value.is_empty(),
        Value::Array(value) => value.is_empty(),
        Value::Object(value) => value.is_empty(),
        _ => false,
    }
}

fn array_contains(array: Option<&Value>, needle: &Value) -> bool {
    array
        .and_then(Value::as_array)
        .is_some_and(|values| values.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evaluate(input: &str, properties: Value) -> (Value, HashSet<String>) {
        let properties = properties.as_object().unwrap().clone();
        let file = serde_json::json!({
            "name":"@smith.md",
            "path":"Sources/@smith.md",
            "folder":"Sources",
            "tags":["literature_note"],
            "links":["People/Alice"]
        })
        .as_object()
        .unwrap()
        .clone();
        let formulas = BTreeMap::new();
        let mut unsupported = HashSet::new();
        let value = Evaluator::new(&properties, &file, &formulas, &mut unsupported)
            .evaluate(&parse(input).unwrap());
        (value, unsupported)
    }

    #[test]
    fn evaluates_properties_access_operators_and_methods() {
        let properties = serde_json::json!({
            "author":[{"family":"Smith"}],
            "issued":{"date-parts":[[2023,6,15]]},
            "container-title":"Journal of Examples",
            "year":2023,
            "title":" Example "
        });
        assert_eq!(
            evaluate(
                "author[0].family + ' ' + issued['date-parts'][0][0]",
                properties.clone()
            )
            .0,
            "Smith 2023"
        );
        assert_eq!(
            evaluate("title.trim().lower()", properties.clone()).0,
            "example"
        );
        assert_eq!(
            evaluate("container-title", properties.clone()).0,
            "Journal of Examples"
        );
        assert_eq!(evaluate("year-1", properties.clone()).0, 2022.0);
        assert_eq!(
            evaluate("issued['date-parts'][0][-1] == 15", properties.clone()).0,
            true
        );
        assert_eq!(
            evaluate(
                "file.hasTag('#literature_note') && file.inFolder('Sources')",
                properties.clone()
            )
            .0,
            true
        );
        assert_eq!(evaluate("file.hasLink('People/Alice')", properties).0, true);
    }

    #[test]
    fn rejects_oversized_expression_trees() {
        assert!(
            parse(
                &std::iter::repeat_n("1", 300)
                    .collect::<Vec<_>>()
                    .join(" + ")
            )
            .is_err()
        );
    }

    #[test]
    fn evaluates_formulas_and_reports_cycles_or_unknown_functions() {
        let properties = Map::new();
        let file = Map::new();
        let formulas = BTreeMap::from([
            ("good".into(), parse("if(true, 'yes', 'no')")),
            ("cycle".into(), parse("formula.cycle")),
            ("unknown".into(), parse("mystery(1)")),
        ]);
        let mut unsupported = HashSet::new();
        let mut evaluator = Evaluator::new(&properties, &file, &formulas, &mut unsupported);
        assert_eq!(evaluator.formula("good"), "yes");
        assert_eq!(evaluator.formula("cycle"), Value::Null);
        assert_eq!(evaluator.formula("unknown"), Value::Null);
        assert!(unsupported.contains("formula.cycle:cycle"));
        assert!(unsupported.contains("function:mystery"));
    }
}
