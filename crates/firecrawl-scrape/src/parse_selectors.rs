//! CSS selector dialect for `parseRules`, aligned with cheerio/css-select
//! (cheerio 1.2) as used by the reference implementation.
//!
//! The DOM crate's built-in selector engine rejects several selectors that
//! cheerio accepts (`:is`, `:where`, `:has`, `:contains`, the jQuery
//! positional and form pseudos) and matches type/attribute names
//! case-sensitively. This module parses and evaluates the dialect used by
//! parse rules, including `:scope` inside nested scopes and the jQuery
//! extensions, and doubles as the validator for parse rule selectors.
use kuchikiki::{ElementData, NodeDataRef, NodeRef, iter::NodeIterator};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub(crate) struct SelectorList {
  groups: Vec<Complex>,
}

#[derive(Debug, Clone)]
struct Complex {
  compounds: Vec<Compound>,
  combinators: Vec<Combinator>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Combinator {
  Descendant,
  Child,
  Adjacent,
  Sibling,
}

#[derive(Debug, Clone, Default)]
struct Compound {
  type_selector: Option<TypeSelector>,
  simples: Vec<Simple>,
}

#[derive(Debug, Clone)]
enum TypeSelector {
  Any,
  Name(String),
}

#[derive(Debug, Clone)]
enum Simple {
  Id(String),
  Class(String),
  Attr(AttrTest),
  Pseudo(Pseudo),
  Positional(Positional),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttrOp {
  Exists,
  Equals,
  NotEquals,
  Includes,
  DashMatch,
  Prefix,
  Suffix,
  Substring,
}

#[derive(Debug, Clone)]
struct AttrTest {
  name: String,
  op: AttrOp,
  value: String,
  case_insensitive: bool,
}

#[derive(Debug, Clone)]
enum Pseudo {
  Scope,
  Root,
  Empty,
  FirstChild,
  LastChild,
  OnlyChild,
  FirstOfType,
  LastOfType,
  OnlyOfType,
  NthChild(i64, i64),
  NthLastChild(i64, i64),
  NthOfType(i64, i64),
  NthLastOfType(i64, i64),
  Not(SelectorList),
  Is(SelectorList),
  Has(SelectorList),
  Link,
  Never,
  Enabled,
  Disabled,
  Checked,
  Selected,
  Required,
  Optional,
  Contains {
    text: String,
    case_insensitive: bool,
  },
  Input,
  InputType(String),
  Text,
  Header,
  Parent,
  Positional(Positional),
}

#[derive(Debug, Clone)]
enum Positional {
  First,
  Last,
  Eq(Option<i64>),
  Lt(Option<i64>),
  Gt(Option<i64>),
  Even,
  Odd,
}

fn is_html_element(element: &NodeDataRef<ElementData>) -> bool {
  element.name.ns.as_ref().ends_with("/xhtml")
}

fn element_name(element: &NodeDataRef<ElementData>) -> &str {
  element.name.local.as_ref()
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser {
  chars: Vec<char>,
  pos: usize,
}

impl Parser {
  fn new(src: &str) -> Self {
    Self {
      chars: src.chars().collect(),
      pos: 0,
    }
  }

  fn peek(&self) -> Option<char> {
    self.chars.get(self.pos).copied()
  }

  fn bump(&mut self) -> Option<char> {
    let ch = self.peek()?;
    self.pos = self.pos.saturating_add(1);
    Some(ch)
  }

  fn skip_ws(&mut self) -> bool {
    let start = self.pos;
    while self.peek().is_some_and(char::is_whitespace) {
      self.pos = self.pos.saturating_add(1);
    }
    self.pos != start
  }

  fn starts_ident(&self) -> bool {
    match self.peek() {
      Some(c) => c == '\\' || c == '_' || c == '-' || c.is_ascii_alphabetic() || !c.is_ascii(),
      None => false,
    }
  }

  fn parse_escape(&mut self) -> Result<char, ()> {
    // `\` already consumed.
    let first = self.peek().ok_or(())?;
    if first.is_ascii_hexdigit() {
      let mut value = 0_u32;
      let mut count = 0_usize;
      while count < 6 && self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
        if let Some(ch) = self.bump()
          && let Some(digit) = ch.to_digit(16)
        {
          value = value.saturating_mul(16).saturating_add(digit);
        }
        count = count.saturating_add(1);
      }
      if self.peek().is_some_and(char::is_whitespace) {
        self.bump();
      }
      if value == 0 || value > 0x10_ffff {
        return Err(());
      }
      char::from_u32(value).ok_or(())
    } else {
      self.bump().ok_or(())
    }
  }

  fn parse_ident(&mut self) -> Result<String, ()> {
    let mut out = String::new();
    while let Some(c) = self.peek() {
      if c == '\\' {
        self.bump();
        out.push(self.parse_escape()?);
      } else if c == '_' || c == '-' || c.is_ascii_alphanumeric() || !c.is_ascii() {
        self.bump();
        out.push(c);
      } else {
        break;
      }
    }
    if out.is_empty() {
      return Err(());
    }
    Ok(out)
  }

  fn parse_string(&mut self) -> Result<String, ()> {
    let quote = self.bump().ok_or(())?;
    if quote != '"' && quote != '\'' {
      return Err(());
    }
    let mut out = String::new();
    loop {
      let ch = self.bump().ok_or(())?;
      if ch == quote {
        return Ok(out);
      }
      if ch == '\\' {
        out.push(self.parse_escape()?);
      } else {
        out.push(ch);
      }
    }
  }

  fn parse_unquoted_value(&mut self) -> Result<String, ()> {
    let mut out = String::new();
    while let Some(c) = self.peek() {
      if c.is_whitespace() || c == ']' || c == '"' || c == '\'' {
        break;
      }
      if c == '\\' {
        self.bump();
        out.push(self.parse_escape()?);
      } else {
        self.bump();
        out.push(c);
      }
    }
    if out.is_empty() {
      return Err(());
    }
    Ok(out)
  }

  fn parse_list(&mut self) -> Result<SelectorList, ()> {
    self.skip_ws();
    if self.peek().is_none() {
      return Err(());
    }
    let mut groups = Vec::new();
    loop {
      self.skip_ws();
      groups.push(self.parse_complex()?);
      self.skip_ws();
      match self.peek() {
        None => break,
        Some(',') => {
          self.bump();
          self.skip_ws();
          if self.peek().is_none() {
            return Err(());
          }
        }
        Some(_) => return Err(()),
      }
    }
    Ok(SelectorList { groups })
  }

  fn parse_complex(&mut self) -> Result<Complex, ()> {
    let mut compounds: Vec<Compound> = Vec::new();
    let mut combinators: Vec<Combinator> = Vec::new();
    self.skip_ws();
    if let Some(c) = self.peek()
      && matches!(c, '>' | '+' | '~')
    {
      self.bump();
      let combinator = match c {
        '>' => Combinator::Child,
        '+' => Combinator::Adjacent,
        _ => Combinator::Sibling,
      };
      self.skip_ws();
      compounds.push(scope_compound());
      combinators.push(combinator);
    }
    loop {
      let compound = self.parse_compound()?;
      compounds.push(compound);
      let had_ws = self.skip_ws();
      let Some(next) = self.peek() else {
        break;
      };
      if next == ',' || next == ')' {
        break;
      }
      let combinator = match next {
        '>' => {
          self.bump();
          self.skip_ws();
          Combinator::Child
        }
        '+' => {
          self.bump();
          self.skip_ws();
          Combinator::Adjacent
        }
        '~' => {
          self.bump();
          self.skip_ws();
          Combinator::Sibling
        }
        _ if had_ws => Combinator::Descendant,
        _ => return Err(()),
      };
      if self.peek().is_none() || matches!(self.peek(), Some(',') | Some(')')) {
        return Err(());
      }
      combinators.push(combinator);
    }
    if compounds.is_empty() || combinators.len().saturating_add(1) != compounds.len() {
      return Err(());
    }
    Ok(Complex {
      compounds,
      combinators,
    })
  }

  fn parse_compound(&mut self) -> Result<Compound, ()> {
    let mut compound = Compound::default();
    let mut any = false;
    if self.peek() == Some('*') {
      self.bump();
      compound.type_selector = Some(TypeSelector::Any);
      any = true;
    } else if self.starts_ident() {
      let name = self.parse_ident()?;
      compound.type_selector = Some(TypeSelector::Name(name.to_ascii_lowercase()));
      any = true;
    }
    loop {
      match self.peek() {
        Some('#') => {
          self.bump();
          let id = self.parse_ident()?;
          compound.simples.push(Simple::Id(id));
          any = true;
        }
        Some('.') => {
          self.bump();
          let class = self.parse_ident()?;
          compound.simples.push(Simple::Class(class));
          any = true;
        }
        Some('[') => {
          let attr = self.parse_attr()?;
          compound.simples.push(Simple::Attr(attr));
          any = true;
        }
        Some(':') => {
          let pseudo = self.parse_pseudo()?;
          match pseudo {
            Pseudo::Positional(p) => compound.simples.push(Simple::Positional(p)),
            other => compound.simples.push(Simple::Pseudo(other)),
          }
          any = true;
        }
        _ => break,
      }
    }
    if !any {
      return Err(());
    }
    Ok(compound)
  }

  fn parse_attr(&mut self) -> Result<AttrTest, ()> {
    if self.bump() != Some('[') {
      return Err(());
    }
    self.skip_ws();
    let raw_name = self.parse_ident()?;
    let name = raw_name.to_ascii_lowercase();
    self.skip_ws();
    if self.peek() == Some(']') {
      self.bump();
      return Ok(AttrTest {
        name,
        op: AttrOp::Exists,
        value: String::new(),
        case_insensitive: false,
      });
    }
    let op = match self.bump().ok_or(())? {
      '=' => AttrOp::Equals,
      '!' => {
        if self.bump() != Some('=') {
          return Err(());
        }
        AttrOp::NotEquals
      }
      '~' => {
        if self.bump() != Some('=') {
          return Err(());
        }
        AttrOp::Includes
      }
      '|' => {
        if self.bump() != Some('=') {
          return Err(());
        }
        AttrOp::DashMatch
      }
      '^' => {
        if self.bump() != Some('=') {
          return Err(());
        }
        AttrOp::Prefix
      }
      '$' => {
        if self.bump() != Some('=') {
          return Err(());
        }
        AttrOp::Suffix
      }
      '*' => {
        if self.bump() != Some('=') {
          return Err(());
        }
        AttrOp::Substring
      }
      _ => return Err(()),
    };
    self.skip_ws();
    let value = match self.peek() {
      Some('"') | Some('\'') => self.parse_string()?,
      _ => self.parse_unquoted_value()?,
    };
    self.skip_ws();
    let mut case_insensitive = default_case_insensitive(&name);
    if self.peek() != Some(']') {
      let flag = self.parse_ident()?;
      if flag.eq_ignore_ascii_case("i") {
        case_insensitive = true;
      } else if flag.eq_ignore_ascii_case("s") {
        case_insensitive = false;
      } else {
        return Err(());
      }
      self.skip_ws();
    }
    if self.bump() != Some(']') {
      return Err(());
    }
    Ok(AttrTest {
      name,
      op,
      value,
      case_insensitive,
    })
  }

  fn capture_paren(&mut self) -> Result<String, ()> {
    if self.bump() != Some('(') {
      return Err(());
    }
    let mut depth = 1_i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut out = String::new();
    while let Some(ch) = self.bump() {
      if escaped {
        out.push(ch);
        escaped = false;
        continue;
      }
      if ch == '\\' {
        out.push(ch);
        escaped = true;
        continue;
      }
      if let Some(q) = quote {
        out.push(ch);
        if ch == q {
          quote = None;
        }
        continue;
      }
      match ch {
        '"' | '\'' => {
          quote = Some(ch);
          out.push(ch);
        }
        '(' => {
          depth = depth.saturating_add(1);
          out.push(ch);
        }
        ')' => {
          depth = depth.saturating_sub(1);
          if depth == 0 {
            return Ok(out);
          }
          out.push(ch);
        }
        _ => out.push(ch),
      }
    }
    Err(())
  }

  fn parse_pseudo(&mut self) -> Result<Pseudo, ()> {
    if self.bump() != Some(':') {
      return Err(());
    }
    if self.peek() == Some(':') {
      return Err(());
    }
    let name = self.parse_ident()?.to_ascii_lowercase();
    if self.peek() == Some('(') {
      let inner = self.capture_paren()?;
      return match name.as_str() {
        "not" => {
          let mut parser = Parser::new(&inner);
          Ok(Pseudo::Not(parser.parse_list()?))
        }
        "is" => {
          let mut parser = Parser::new(&inner);
          Ok(Pseudo::Is(parser.parse_list()?))
        }
        "where" => {
          let mut parser = Parser::new(&inner);
          Ok(Pseudo::Is(parser.parse_list()?))
        }
        "has" => {
          let mut parser = Parser::new(&inner);
          Ok(Pseudo::Has(parser.parse_list()?))
        }
        "contains" | "icontains" => {
          let trimmed = inner.trim();
          let text = strip_quotes(trimmed);
          Ok(Pseudo::Contains {
            text,
            case_insensitive: name == "icontains",
          })
        }
        "nth-child" => {
          let (a, b) = parse_nth(&inner)?;
          Ok(Pseudo::NthChild(a, b))
        }
        "nth-last-child" => {
          let (a, b) = parse_nth(&inner)?;
          Ok(Pseudo::NthLastChild(a, b))
        }
        "nth-of-type" => {
          let (a, b) = parse_nth(&inner)?;
          Ok(Pseudo::NthOfType(a, b))
        }
        "nth-last-of-type" => {
          let (a, b) = parse_nth(&inner)?;
          Ok(Pseudo::NthLastOfType(a, b))
        }
        "eq" => Ok(Pseudo::Positional(Positional::Eq(parse_optional_int(
          &inner,
        )))),
        "lt" => Ok(Pseudo::Positional(Positional::Lt(parse_optional_int(
          &inner,
        )))),
        "gt" => Ok(Pseudo::Positional(Positional::Gt(parse_optional_int(
          &inner,
        )))),
        _ => Err(()),
      };
    }
    match name.as_str() {
      "scope" => Ok(Pseudo::Scope),
      "root" => Ok(Pseudo::Root),
      "empty" => Ok(Pseudo::Empty),
      "first-child" => Ok(Pseudo::FirstChild),
      "last-child" => Ok(Pseudo::LastChild),
      "only-child" => Ok(Pseudo::OnlyChild),
      "first-of-type" => Ok(Pseudo::FirstOfType),
      "last-of-type" => Ok(Pseudo::LastOfType),
      "only-of-type" => Ok(Pseudo::OnlyOfType),
      "link" | "any-link" => Ok(Pseudo::Link),
      "visited" | "hover" | "active" | "focus" => Ok(Pseudo::Never),
      "enabled" => Ok(Pseudo::Enabled),
      "disabled" => Ok(Pseudo::Disabled),
      "checked" => Ok(Pseudo::Checked),
      "selected" => Ok(Pseudo::Selected),
      "required" => Ok(Pseudo::Required),
      "optional" => Ok(Pseudo::Optional),
      "first" => Ok(Pseudo::Positional(Positional::First)),
      "last" => Ok(Pseudo::Positional(Positional::Last)),
      "even" => Ok(Pseudo::Positional(Positional::Even)),
      "odd" => Ok(Pseudo::Positional(Positional::Odd)),
      "header" => Ok(Pseudo::Header),
      "parent" => Ok(Pseudo::Parent),
      "input" => Ok(Pseudo::Input),
      "text" => Ok(Pseudo::Text),
      "checkbox" | "radio" | "file" | "password" | "submit" | "reset" | "button" | "image" => {
        Ok(Pseudo::InputType(name))
      }
      _ => Err(()),
    }
  }
}

fn scope_compound() -> Compound {
  Compound {
    type_selector: None,
    simples: vec![Simple::Pseudo(Pseudo::Scope)],
  }
}

fn strip_quotes(raw: &str) -> String {
  let chars: Vec<char> = raw.chars().collect();
  if chars.len() >= 2 {
    let first = chars.first().copied();
    let last = chars.last().copied();
    if let (Some(a), Some(b)) = (first, last)
      && a == b
      && (a == '"' || a == '\'')
    {
      return chars
        .get(1..chars.len().saturating_sub(1))
        .map(|inner| inner.iter().collect())
        .unwrap_or_default();
    }
  }
  raw.to_string()
}

fn parse_optional_int(raw: &str) -> Option<i64> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return None;
  }
  trimmed.parse::<i64>().ok()
}

fn parse_nth(raw: &str) -> Result<(i64, i64), ()> {
  let compact: String = raw
    .chars()
    .filter(|c| !c.is_whitespace())
    .map(|c| c.to_ascii_lowercase())
    .collect();
  if compact.is_empty() {
    return Err(());
  }
  if compact == "odd" {
    return Ok((2, 1));
  }
  if compact == "even" {
    return Ok((2, 0));
  }
  let Some(n_index) = compact.find('n') else {
    let b = compact.parse::<i64>().map_err(|_| ())?;
    return Ok((0, b));
  };
  let a_part = compact.get(..n_index).unwrap_or_default();
  let b_part = compact.get(n_index.saturating_add(1)..).unwrap_or_default();
  let a = match a_part {
    "" | "+" => 1,
    "-" => -1,
    other => other.parse::<i64>().map_err(|_| ())?,
  };
  let b = if b_part.is_empty() {
    0
  } else {
    b_part.parse::<i64>().map_err(|_| ())?
  };
  Ok((a, b))
}

const CASE_INSENSITIVE_ATTRS: &[&str] = &[
  "accept",
  "accept-charset",
  "align",
  "alink",
  "axis",
  "bgcolor",
  "charset",
  "checked",
  "clear",
  "codetype",
  "color",
  "compact",
  "declare",
  "defer",
  "dir",
  "direction",
  "disabled",
  "enctype",
  "face",
  "frame",
  "hreflang",
  "http-equiv",
  "lang",
  "language",
  "link",
  "media",
  "method",
  "multiple",
  "nohref",
  "noresize",
  "noshade",
  "nowrap",
  "readonly",
  "rel",
  "rev",
  "rules",
  "scope",
  "scrolling",
  "selected",
  "shape",
  "target",
  "text",
  "type",
  "valign",
  "valuetype",
  "vlink",
];

fn default_case_insensitive(name: &str) -> bool {
  CASE_INSENSITIVE_ATTRS.contains(&name)
}

pub(crate) fn compile(selector: &str) -> Result<SelectorList, ()> {
  let trimmed = selector.trim();
  if trimmed.is_empty() || trimmed.starts_with('<') {
    return Err(());
  }
  let mut parser = Parser::new(trimmed);
  let list = parser.parse_list()?;
  if parser.peek().is_some() {
    return Err(());
  }
  Ok(list)
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

struct MatchCtx<'a> {
  scope: Option<&'a NodeRef>,
}

fn parent_element(element: &NodeDataRef<ElementData>) -> Option<NodeDataRef<ElementData>> {
  element
    .as_node()
    .parent()
    .and_then(NodeRef::into_element_ref)
}

fn prev_sibling_element(element: &NodeDataRef<ElementData>) -> Option<NodeDataRef<ElementData>> {
  element.as_node().preceding_siblings().elements().next()
}

fn next_sibling_element(element: &NodeDataRef<ElementData>) -> Option<NodeDataRef<ElementData>> {
  element.as_node().following_siblings().elements().next()
}

fn is_descendant_of(node: &NodeRef, ancestor: &NodeRef) -> bool {
  let mut current = node.parent();
  while let Some(parent) = current {
    if &parent == ancestor {
      return true;
    }
    current = parent.parent();
  }
  false
}

fn attr_value(element: &NodeDataRef<ElementData>, name: &str) -> Option<String> {
  let attrs = element.attributes.borrow();
  attrs.map.iter().find_map(|(key, value)| {
    (key.ns.as_ref().is_empty() && key.local.as_ref() == name).then(|| value.value.clone())
  })
}

fn match_attr_value(actual: &str, test: &AttrTest) -> bool {
  let ci = test.case_insensitive;
  let eq = |a: &str, b: &str| {
    if ci {
      a.eq_ignore_ascii_case(b)
    } else {
      a == b
    }
  };
  match test.op {
    AttrOp::Exists => true,
    AttrOp::Equals => eq(actual, &test.value),
    AttrOp::NotEquals => !eq(actual, &test.value),
    AttrOp::Includes => {
      !test.value.is_empty()
        && actual
          .split(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'))
          .any(|part| eq(part, &test.value))
    }
    AttrOp::DashMatch => {
      eq(actual, &test.value) || {
        let prefix = format!("{}-", test.value);
        if ci {
          actual.len() > prefix.len()
            && actual
              .get(..prefix.len())
              .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
        } else {
          actual.starts_with(&prefix)
        }
      }
    }
    AttrOp::Prefix => {
      if test.value.is_empty() {
        return false;
      }
      actual
        .get(..test.value.len())
        .is_some_and(|head| eq(head, &test.value))
    }
    AttrOp::Suffix => {
      if test.value.is_empty() {
        return false;
      }
      actual.len() >= test.value.len()
        && actual
          .get(actual.len().saturating_sub(test.value.len())..)
          .is_some_and(|tail| eq(tail, &test.value))
    }
    AttrOp::Substring => {
      if test.value.is_empty() {
        return false;
      }
      if ci {
        actual
          .to_ascii_lowercase()
          .contains(&test.value.to_ascii_lowercase())
      } else {
        actual.contains(&test.value)
      }
    }
  }
}

fn nth_matches(a: i64, b: i64, index: i64) -> bool {
  if a == 0 {
    return index == b;
  }
  let Some(diff) = index.checked_sub(b) else {
    return false;
  };
  if diff.checked_rem(a) != Some(0) {
    return false;
  }
  let Some(n) = diff.checked_div(a) else {
    return false;
  };
  n >= 0
}

fn sibling_index(element: &NodeDataRef<ElementData>, from_end: bool) -> i64 {
  let Some(parent) = element.as_node().parent() else {
    return 0;
  };
  let mut index = 0_i64;
  let mut found = false;
  for child in parent.children() {
    if let Some(el) = child.clone().into_element_ref() {
      index = index.saturating_add(1);
      if el.as_node() == element.as_node() {
        found = true;
        break;
      }
    }
  }
  if !found {
    return 0;
  }
  if !from_end {
    return index;
  }
  let mut total = 0_i64;
  for child in parent.children() {
    if child.as_element().is_some() {
      total = total.saturating_add(1);
    }
  }
  total.saturating_sub(index).saturating_add(1)
}

fn type_sibling_index(element: &NodeDataRef<ElementData>, from_end: bool) -> i64 {
  let Some(parent) = element.as_node().parent() else {
    return 0;
  };
  let name = element_name(element).to_ascii_lowercase();
  let ns = element.name.ns.clone();
  let mut index = 0_i64;
  let mut found = false;
  for child in parent.children() {
    if let Some(el) = child.clone().into_element_ref()
      && el.name.ns == ns
      && element_name(&el).eq_ignore_ascii_case(&name)
    {
      index = index.saturating_add(1);
      if el.as_node() == element.as_node() {
        found = true;
        break;
      }
    }
  }
  if !found {
    return 0;
  }
  if !from_end {
    return index;
  }
  let mut total = 0_i64;
  for child in parent.children() {
    if let Some(el) = child.clone().into_element_ref()
      && el.name.ns == ns
      && element_name(&el).eq_ignore_ascii_case(&name)
    {
      total = total.saturating_add(1);
    }
  }
  total.saturating_sub(index).saturating_add(1)
}

fn is_empty_element(element: &NodeDataRef<ElementData>) -> bool {
  element.as_node().children().all(|child| {
    if let Some(text) = child.as_text() {
      text.borrow().is_empty()
    } else {
      child.as_element().is_none()
    }
  })
}

fn is_disableable(element: &NodeDataRef<ElementData>) -> bool {
  matches!(
    element_name(element).to_ascii_lowercase().as_str(),
    "input" | "button" | "select" | "textarea" | "optgroup" | "option" | "fieldset"
  )
}

fn match_pseudo(element: &NodeDataRef<ElementData>, pseudo: &Pseudo, ctx: &MatchCtx<'_>) -> bool {
  match pseudo {
    Pseudo::Scope => ctx.scope.is_some_and(|scope| scope == element.as_node()),
    Pseudo::Root => element
      .as_node()
      .parent()
      .is_some_and(|parent| matches!(*parent.data(), kuchikiki::NodeData::Document(_))),
    Pseudo::Empty => is_empty_element(element),
    Pseudo::FirstChild => sibling_index(element, false) == 1,
    Pseudo::LastChild => {
      let index = sibling_index(element, false);
      index > 0 && index == sibling_index(element, true)
    }
    Pseudo::OnlyChild => sibling_index(element, false) == 1 && sibling_index(element, true) == 1,
    Pseudo::FirstOfType => type_sibling_index(element, false) == 1,
    Pseudo::LastOfType => {
      let index = type_sibling_index(element, false);
      index > 0 && index == type_sibling_index(element, true)
    }
    Pseudo::OnlyOfType => {
      type_sibling_index(element, false) == 1 && type_sibling_index(element, true) == 1
    }
    Pseudo::NthChild(a, b) => nth_matches(*a, *b, sibling_index(element, false)),
    Pseudo::NthLastChild(a, b) => nth_matches(*a, *b, sibling_index(element, true)),
    Pseudo::NthOfType(a, b) => nth_matches(*a, *b, type_sibling_index(element, false)),
    Pseudo::NthLastOfType(a, b) => nth_matches(*a, *b, type_sibling_index(element, true)),
    Pseudo::Not(list) => !matches_list_element(element, list, ctx),
    Pseudo::Is(list) => matches_list_element(element, list, ctx),
    Pseudo::Has(list) => list.groups.iter().any(|rel| matches_relative(element, rel)),
    Pseudo::Link => {
      matches!(
        element_name(element).to_ascii_lowercase().as_str(),
        "a" | "area" | "link"
      ) && attr_value(element, "href").is_some()
    }
    Pseudo::Never => false,
    Pseudo::Enabled => is_disableable(element) && attr_value(element, "disabled").is_none(),
    Pseudo::Disabled => is_disableable(element) && attr_value(element, "disabled").is_some(),
    Pseudo::Checked => {
      let name = element_name(element).to_ascii_lowercase();
      (name == "input" && attr_value(element, "checked").is_some())
        || (name == "option" && attr_value(element, "selected").is_some())
    }
    Pseudo::Selected => {
      element_name(element).eq_ignore_ascii_case("option")
        && attr_value(element, "selected").is_some()
    }
    Pseudo::Required => {
      matches!(
        element_name(element).to_ascii_lowercase().as_str(),
        "input" | "select" | "textarea"
      ) && attr_value(element, "required").is_some()
    }
    Pseudo::Optional => {
      matches!(
        element_name(element).to_ascii_lowercase().as_str(),
        "input" | "select" | "textarea"
      ) && attr_value(element, "required").is_none()
    }
    Pseudo::Contains {
      text,
      case_insensitive,
    } => {
      let content = element.text_contents();
      if *case_insensitive {
        content
          .to_ascii_lowercase()
          .contains(&text.to_ascii_lowercase())
      } else {
        content.contains(text)
      }
    }
    Pseudo::Input => matches!(
      element_name(element).to_ascii_lowercase().as_str(),
      "input" | "select" | "textarea" | "button"
    ),
    Pseudo::Text => {
      element_name(element).eq_ignore_ascii_case("input")
        && attr_value(element, "type")
          .map(|value| value.eq_ignore_ascii_case("text"))
          .unwrap_or(true)
    }
    Pseudo::InputType(kind) => {
      element_name(element).eq_ignore_ascii_case("input")
        && attr_value(element, "type").is_some_and(|value| value.eq_ignore_ascii_case(kind))
    }
    Pseudo::Header => matches!(
      element_name(element).to_ascii_lowercase().as_str(),
      "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
    ),
    Pseudo::Parent => element.as_node().children().next().is_some(),
    Pseudo::Positional(_) => true,
  }
}

fn matches_compound(
  element: &NodeDataRef<ElementData>,
  compound: &Compound,
  ctx: &MatchCtx<'_>,
) -> bool {
  if let Some(type_selector) = &compound.type_selector {
    match type_selector {
      TypeSelector::Any => {}
      TypeSelector::Name(name) => {
        if !element_name(element).eq_ignore_ascii_case(name) {
          return false;
        }
      }
    }
  }
  for simple in &compound.simples {
    let ok = match simple {
      Simple::Id(id) => attr_value(element, "id").is_some_and(|value| value == *id),
      Simple::Class(class) => attr_value(element, "class").is_some_and(|value| {
        value
          .split(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'))
          .any(|part| part == class)
      }),
      Simple::Attr(test) => {
        let actual = attr_value(element, &test.name);
        match test.op {
          AttrOp::Exists => actual.is_some(),
          AttrOp::NotEquals => actual
            .as_deref()
            .is_none_or(|value| match_attr_value(value, test)),
          _ => actual
            .as_deref()
            .is_some_and(|value| match_attr_value(value, test)),
        }
      }
      Simple::Pseudo(pseudo) => match_pseudo(element, pseudo, ctx),
      Simple::Positional(_) => true,
    };
    if !ok {
      return false;
    }
  }
  true
}

fn matches_complex_at(
  element: &NodeDataRef<ElementData>,
  complex: &Complex,
  index: usize,
  ctx: &MatchCtx<'_>,
) -> bool {
  let Some(compound) = complex.compounds.get(index) else {
    return false;
  };
  if !matches_compound(element, compound, ctx) {
    return false;
  }
  if index == 0 {
    return true;
  }
  let Some(combinator) = complex.combinators.get(index.saturating_sub(1)) else {
    return false;
  };
  let prev_index = index.saturating_sub(1);
  match combinator {
    Combinator::Descendant => {
      let mut current = parent_element(element);
      while let Some(ancestor) = current {
        if matches_complex_at(&ancestor, complex, prev_index, ctx) {
          return true;
        }
        if ctx.scope.is_some_and(|scope| ancestor.as_node() == scope) {
          break;
        }
        current = parent_element(&ancestor);
      }
      false
    }
    Combinator::Child => {
      let Some(parent) = parent_element(element) else {
        return false;
      };
      if let Some(scope) = ctx.scope
        && parent.as_node() != scope
        && !is_descendant_of(parent.as_node(), scope)
      {
        return false;
      }
      matches_complex_at(&parent, complex, prev_index, ctx)
    }
    Combinator::Adjacent => {
      let Some(prev) = prev_sibling_element(element) else {
        return false;
      };
      if let Some(scope) = ctx.scope
        && prev.as_node() != scope
        && !is_descendant_of(prev.as_node(), scope)
      {
        return false;
      }
      matches_complex_at(&prev, complex, prev_index, ctx)
    }
    Combinator::Sibling => {
      let mut current = prev_sibling_element(element);
      while let Some(prev) = current {
        if let Some(scope) = ctx.scope
          && prev.as_node() != scope
          && !is_descendant_of(prev.as_node(), scope)
        {
          break;
        }
        if matches_complex_at(&prev, complex, prev_index, ctx) {
          return true;
        }
        current = prev_sibling_element(&prev);
      }
      false
    }
  }
}

fn collect_descendants(node: &NodeRef, out: &mut Vec<NodeDataRef<ElementData>>) {
  for child in node.children() {
    if let Some(element) = child.clone().into_element_ref() {
      out.push(element);
    }
    collect_descendants(&child, out);
  }
}

fn matches_relative(subject: &NodeDataRef<ElementData>, complex: &Complex) -> bool {
  let Some(first) = complex.combinators.first() else {
    return false;
  };
  let mut candidates: Vec<NodeDataRef<ElementData>> = Vec::new();
  match first {
    Combinator::Adjacent => {
      if let Some(next) = next_sibling_element(subject) {
        candidates.push(next.clone());
        collect_descendants(next.as_node(), &mut candidates);
      }
    }
    Combinator::Sibling => {
      let mut current = next_sibling_element(subject);
      while let Some(sibling) = current {
        candidates.push(sibling.clone());
        collect_descendants(sibling.as_node(), &mut candidates);
        current = next_sibling_element(&sibling);
      }
    }
    _ => collect_descendants(subject.as_node(), &mut candidates),
  }
  let scope_node = subject.as_node().clone();
  let ctx = MatchCtx {
    scope: Some(&scope_node),
  };
  let rightmost = complex.compounds.len().saturating_sub(1);
  candidates
    .iter()
    .any(|candidate| matches_complex_at(candidate, complex, rightmost, &ctx))
}

fn matches_list_element(
  element: &NodeDataRef<ElementData>,
  list: &SelectorList,
  ctx: &MatchCtx<'_>,
) -> bool {
  list.groups.iter().any(|complex| {
    let rightmost = complex.compounds.len().saturating_sub(1);
    matches_complex_at(element, complex, rightmost, ctx)
  })
}

fn positional_tests(complex: &Complex) -> Vec<Positional> {
  let Some(compound) = complex.compounds.last() else {
    return Vec::new();
  };
  compound
    .simples
    .iter()
    .filter_map(|simple| match simple {
      Simple::Positional(p) => Some(p.clone()),
      _ => None,
    })
    .collect()
}

fn apply_positional(
  mut matches: Vec<NodeDataRef<ElementData>>,
  positional: &[Positional],
) -> Vec<NodeDataRef<ElementData>> {
  for test in positional {
    let len = matches.len() as i64;
    matches = match test {
      Positional::First => matches.into_iter().take(1).collect(),
      Positional::Last => matches.into_iter().rev().take(1).collect(),
      Positional::Eq(index) => match index {
        Some(index) => {
          let resolved = if *index < 0 {
            len.saturating_add(*index)
          } else {
            *index
          };
          if resolved >= 0
            && let Some(item) = matches.get(resolved as usize)
          {
            vec![item.clone()]
          } else {
            Vec::new()
          }
        }
        None => Vec::new(),
      },
      Positional::Lt(limit) => match limit {
        Some(limit) => {
          let limit = if *limit < 0 {
            len.saturating_add(*limit)
          } else {
            *limit
          };
          let limit = limit.clamp(0, len) as usize;
          matches.into_iter().take(limit).collect()
        }
        None => Vec::new(),
      },
      Positional::Gt(limit) => match limit {
        Some(limit) => {
          let resolved = if *limit < 0 {
            len.saturating_add(*limit)
          } else {
            *limit
          };
          matches
            .into_iter()
            .enumerate()
            .filter_map(|(idx, item)| ((idx as i64) > resolved).then_some(item))
            .collect()
        }
        None => Vec::new(),
      },
      Positional::Even => matches
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| (idx.checked_rem(2) == Some(0)).then_some(item))
        .collect(),
      Positional::Odd => matches
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| (idx.checked_rem(2) == Some(1)).then_some(item))
        .collect(),
    };
  }
  matches
}

fn contains_scope(complex: &Complex) -> bool {
  complex.compounds.iter().any(|compound| {
    compound
      .simples
      .iter()
      .any(|simple| matches!(simple, Simple::Pseudo(Pseudo::Scope)))
  })
}

/// Selects descendants of `scope` (or the document when `scope` is `None`),
/// mirroring `$(selector)` at the top level and `scope.find(selector)` for
/// nested rules. `:scope` inside a nested scope matches the scope element.
pub(crate) fn select(
  root: &NodeRef,
  scope: Option<&NodeRef>,
  list: &SelectorList,
) -> Vec<NodeDataRef<ElementData>> {
  let scope_node = scope.unwrap_or(root);
  let mut candidates: Vec<NodeDataRef<ElementData>> = Vec::new();
  if scope.is_some()
    && list.groups.iter().any(contains_scope)
    && let Some(element) = scope_node.clone().into_element_ref()
  {
    candidates.push(element);
  }
  collect_descendants(scope_node, &mut candidates);
  let ctx = MatchCtx { scope };
  let mut group_results: Vec<HashSet<usize>> = Vec::new();
  for complex in &list.groups {
    let rightmost = complex.compounds.len().saturating_sub(1);
    let matched: Vec<(usize, NodeDataRef<ElementData>)> = candidates
      .iter()
      .enumerate()
      .filter_map(|(idx, candidate)| {
        matches_complex_at(candidate, complex, rightmost, &ctx).then(|| (idx, candidate.clone()))
      })
      .collect();
    let positional = positional_tests(complex);
    let filtered = if positional.is_empty() {
      matched.into_iter().map(|(idx, _)| idx).collect()
    } else {
      let kept = apply_positional(
        matched.iter().map(|(_, el)| el.clone()).collect(),
        &positional,
      );
      matched
        .iter()
        .filter_map(|(idx, el)| {
          kept
            .iter()
            .any(|keep| keep.as_node() == el.as_node())
            .then_some(*idx)
        })
        .collect()
    };
    group_results.push(filtered);
  }
  candidates
    .into_iter()
    .enumerate()
    .filter_map(|(idx, candidate)| {
      group_results
        .iter()
        .any(|indices| indices.contains(&idx))
        .then_some(candidate)
    })
    .collect()
}

/// Whether an element is in a foreign (non-HTML) namespace, matching the
/// reference's `isForeignNamespace` check for attribute outputs.
pub(crate) fn is_foreign_namespace(element: &NodeDataRef<ElementData>) -> bool {
  !is_html_element(element)
}

#[cfg(test)]
mod tests {
  use super::*;
  use kuchikiki::{parse_html, traits::TendrilSink};

  fn run(html: &str, selector: &str) -> Result<usize, ()> {
    let root = parse_html().one(html).document_node;
    let list = compile(selector)?;
    Ok(select(&root, None, &list).len())
  }

  #[test]
  fn accepts_cheerio_dialect_and_rejects_invalid_selectors() {
    assert!(compile("div.foo\\@bar").is_ok());
    assert!(compile("article.card > h2:first-child").is_ok());
    assert!(compile("div:has(> p)").is_ok());
    assert!(compile("p:contains('Hello')").is_ok());
    assert!(compile("p:eq(1)").is_ok());
    for bad in [
      "",
      "<div>hello</div>",
      "div[[[",
      "a::before",
      "a:lang(en)",
      "a:not()",
      "a:has()",
      "a:nth-child(foo)",
      "p,",
      "[data-x=1 x]",
      "*|p",
    ] {
      assert!(compile(bad).is_err(), "expected invalid: {bad}");
    }
  }

  #[test]
  fn matches_cheerio_extensions() {
    let html = r#"<html><body>
      <div id="a" class="Box foo" data-x="1"><p class="p">Hello <b>World</b></p><p class="p2">Second</p><span></span></div>
      <div id="b" class="bar"><a href="https://x.test/A">A</a><input type="checkbox" checked><input type="text" value="v"><ul><li>1</li><li>2</li><li>3</li></ul></div>
    </body></html>"#;
    assert_eq!(run(html, "DIV"), Ok(2));
    assert_eq!(run(html, "div[data-X]"), Ok(1));
    assert_eq!(run(html, "div[data-x!=2]"), Ok(2));
    assert_eq!(run(html, "input[type='text']"), Ok(1));
    assert_eq!(run(html, "p:contains('Hello')"), Ok(1));
    assert_eq!(run(html, "p:icontains('hello')"), Ok(1));
    assert_eq!(run(html, "p:first"), Ok(1));
    assert_eq!(run(html, "p:last"), Ok(1));
    assert_eq!(run(html, "p:eq(1)"), Ok(1));
    assert_eq!(run(html, "p:lt(1)"), Ok(1));
    assert_eq!(run(html, "p:gt(0)"), Ok(1));
    assert_eq!(run(html, "input:checked"), Ok(1));
    assert_eq!(run(html, "input:enabled"), Ok(2));
    assert_eq!(run(html, "input:text"), Ok(1));
    assert_eq!(run(html, "div:has(> p)"), Ok(1));
    assert_eq!(run(html, "div:is(.bar)"), Ok(1));
    assert_eq!(run(html, "div:where(.bar)"), Ok(1));
    assert_eq!(run(html, "div:not(.bar, .baz)"), Ok(1));
    assert_eq!(run(html, "span:empty"), Ok(1));
    assert_eq!(run(html, "li:nth-child(2n+1)"), Ok(2));
  }

  #[test]
  fn scope_matches_nested_scope_element() {
    let root = parse_html()
      .one(r#"<article class="card" data-id="p-1"><h2>X</h2></article>"#)
      .document_node;
    let article = select(
      &root,
      None,
      &compile("article.card").unwrap_or_else(|_| SelectorList { groups: vec![] }),
    )
    .into_iter()
    .next()
    .expect("article");
    let list = compile(":scope").unwrap_or_else(|_| SelectorList { groups: vec![] });
    let matched = select(&root, Some(article.as_node()), &list);
    assert_eq!(matched.len(), 1);
    assert_eq!(matched.first().map(|el| element_name(el)), Some("article"));
    let top = select(&root, None, &list);
    assert!(top.is_empty());
  }
}
