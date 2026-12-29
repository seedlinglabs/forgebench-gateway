//! JSON Schema to the OpenAPI subset of Gemini.
//!
//! A port of LiteLLM's conversion with its order of steps and its oddities, because the result
//! must be the one Python sends. Any shape on which Python raises is [`Bad`].

use crate::json::{Bad, J, Members, R, Str, find, find_mut, obj, only, pop, s, set};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

/// Deepest nesting of a schema.
const MAX_DEPTH: usize = 100;
/// All copies of referenced definitions together, as estimated JSON.
const MAX_COPIED: usize = 10_000_000;
/// Deeper trees overflow Python's stack.
const MAX_TREE: usize = 900;

/// The members Gemini's `Schema` has.
const FIELDS: [&str; 21] = [
    "type",
    "format",
    "title",
    "description",
    "nullable",
    "default",
    "items",
    "minItems",
    "maxItems",
    "enum",
    "properties",
    "propertyOrdering",
    "required",
    "minProperties",
    "maxProperties",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "pattern",
    "example",
];
/// The last one. It gets its own treatment.
const ANY_OF: &str = "anyOf";

/// Members that move into the object and array branches of a `type` list.
const BRANCH_FIELDS: [&str; 8] = [
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
];

/// Delete `"additionalProperties": false` and every `strict`, at any depth and under any name.
pub(super) fn strip(value: &mut J<'_>) {
    match value {
        J::Obj(members) => {
            members.retain(|(key, value)| match key.raw() {
                "additionalProperties" => !matches!(value, J::Bool(false)),
                "strict" => false,
                _ => true,
            });
            members.iter_mut().for_each(|(_, value)| strip(value));
        }
        J::Arr(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}

/// Convert the parameters of one function.
pub(super) fn convert(mut schema: J<'_>) -> R<J<'_>> {
    let J::Obj(members) = &mut schema else { return Err(Bad) };
    let defs = pop(members, "$defs").unwrap_or(J::Obj(Vec::new()));
    let mut schema = expand(schema, defs)?;
    nullable(&mut schema, 0)?;
    types(&mut schema, 0, &mut 0)?;
    blank_enums(&mut schema, 0)?;
    enums(&mut schema, 0)?;
    items(&mut schema, 0)?;
    object_types(&mut schema)?;
    filter(schema)
}

// --- references ----------------------------------------------------------------------------

/// Whether a reference is anywhere. Without one, only the shape of definitions matters.
fn has_ref(value: &J<'_>) -> R<bool> {
    let mut stack = vec![value];
    let mut bad = false;
    while let Some(value) = stack.pop() {
        match value {
            J::Obj(members) => {
                for (key, value) in members {
                    match key.raw() {
                        "$ref" => return Ok(true),
                        "$defs" | "definitions" => bad |= !matches!(value, J::Obj(_)),
                        _ => {}
                    }
                    stack.push(value);
                }
            }
            J::Arr(items) => stack.extend(items),
            _ => {}
        }
    }
    if bad { Err(Bad) } else { Ok(false) }
}

type Id = usize;

/// Python expands references in a graph of shared, mutable objects, and with circular
/// references the result depends on what was replaced so far. So this does the same with IDs.
enum Node<'a> {
    Leaf(J<'a>),
    Arr(Vec<Id>),
    Obj(Vec<(Str<'a>, Id)>),
}

/// Definitions visible at one place. Inner names hide outer ones.
struct Scope {
    names: HashMap<String, Id>,
    outer: Option<Rc<Scope>>,
}

impl Scope {
    fn get(scope: &Rc<Scope>, name: &str) -> Option<Id> {
        let mut at = Some(scope);
        while let Some(scope) = at {
            if let Some(id) = scope.names.get(name) {
                return Some(*id);
            }
            at = scope.outer.as_ref();
        }
        None
    }
}

/// References on the way to one place.
struct Chain {
    name: String,
    outer: Option<Rc<Chain>>,
}

impl Chain {
    fn has(chain: &Option<Rc<Chain>>, name: &str) -> bool {
        let mut at = chain.as_ref();
        while let Some(chain) = at {
            if chain.name == name {
                return true;
            }
            at = chain.outer.as_ref();
        }
        false
    }
}

struct Graph<'a> {
    nodes: Vec<Node<'a>>,
}

impl<'a> Graph<'a> {
    fn add(&mut self, node: Node<'a>) -> Id {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn load(&mut self, value: J<'a>) -> Id {
        let node = match value {
            J::Arr(items) => Node::Arr(items.into_iter().map(|item| self.load(item)).collect()),
            J::Obj(members) => {
                Node::Obj(members.into_iter().map(|(key, value)| (key, self.load(value))).collect())
            }
            leaf => Node::Leaf(leaf),
        };
        self.add(node)
    }

    fn unload(&mut self, id: Id, depth: usize) -> R<J<'a>> {
        if depth > MAX_TREE {
            return Err(Bad);
        }
        let node = std::mem::replace(self.nodes.get_mut(id).ok_or(Bad)?, Node::Leaf(J::Null));
        Ok(match node {
            Node::Leaf(value) => value,
            Node::Arr(items) => {
                J::Arr(items.into_iter().map(|id| self.unload(id, depth + 1)).collect::<R<_>>()?)
            }
            Node::Obj(members) => J::Obj(
                members
                    .into_iter()
                    .map(|(key, id)| Ok((key, self.unload(id, depth + 1)?)))
                    .collect::<R<_>>()?,
            ),
        })
    }

    fn members(&self, id: Id) -> R<&Vec<(Str<'a>, Id)>> {
        if let Some(Node::Obj(members)) = self.nodes.get(id) { Ok(members) } else { Err(Bad) }
    }

    fn member(&self, id: Id, name: &str) -> R<Option<Id>> {
        Ok(self.members(id)?.iter().find(|(key, _)| key.raw() == name).map(|(_, id)| *id))
    }

    /// `{**scope, **node["$defs"], **node["definitions"]}`.
    fn scope(&self, id: Id, outer: &Rc<Scope>) -> R<Rc<Scope>> {
        let mut names = HashMap::new();
        for field in ["$defs", "definitions"] {
            if let Some(defs) = self.member(id, field)? {
                names.extend(self.members(defs)?.iter().map(|(k, id)| (k.raw().to_owned(), *id)));
            }
        }
        Ok(if names.is_empty() {
            Rc::clone(outer)
        } else {
            Rc::new(Scope { names, outer: Some(Rc::clone(outer)) })
        })
    }

    /// Python's `_estimate_json_bytes`.
    fn size(&self, id: Id) -> usize {
        let (mut total, mut stack) = (0, vec![id]);
        while let Some(id) = stack.pop() {
            match self.nodes.get(id) {
                Some(Node::Obj(members)) => {
                    total += 2;
                    for (key, id) in members {
                        total += key.len() + 4;
                        stack.push(*id);
                    }
                }
                Some(Node::Arr(items)) => {
                    total += 2 + items.len().saturating_sub(1);
                    stack.extend(items);
                }
                Some(Node::Leaf(leaf)) => total += leaf_size(leaf),
                None => {}
            }
        }
        total
    }

    fn copy(&mut self, id: Id, depth: usize) -> R<Id> {
        if depth > MAX_TREE {
            return Err(Bad);
        }
        let node = match self.nodes.get(id).ok_or(Bad)? {
            Node::Leaf(leaf) => Node::Leaf(leaf.clone()),
            Node::Arr(items) => {
                let items = items.clone();
                Node::Arr(items.into_iter().map(|id| self.copy(id, depth + 1)).collect::<R<_>>()?)
            }
            Node::Obj(members) => {
                let members = members.clone();
                Node::Obj(
                    members
                        .into_iter()
                        .map(|(key, id)| Ok((key, self.copy(id, depth + 1)?)))
                        .collect::<R<_>>()?,
                )
            }
        };
        Ok(self.add(node))
    }
}

fn leaf_size(leaf: &J<'_>) -> usize {
    match leaf {
        J::Null | J::Bool(true) => 4,
        J::Bool(false) => 5,
        J::Str(text) => text.len() + 2,
        _ => 24,
    }
}

/// Python's `unpack_defs`: replace every reference to a definition by a copy, breadth first.
/// A circular reference stays where it closes the circle.
fn expand<'a>(schema: J<'a>, defs: J<'a>) -> R<J<'a>> {
    if !matches!(defs, J::Obj(_)) {
        return Err(Bad);
    }
    // Definitions that nothing refers to are never looked at.
    if !has_ref(&schema)? {
        return Ok(schema);
    }
    let mut graph = Graph { nodes: Vec::new() };
    let root = graph.load(schema);
    let defs = graph.load(defs);
    let names = graph.members(defs)?.iter().map(|(k, id)| (k.raw().to_owned(), *id)).collect();
    let scope = graph.scope(root, &Rc::new(Scope { names, outer: None }))?;
    let mut copied = 0;
    // The node, its place in its parent, the definitions it sees and the references above it.
    let mut queue = VecDeque::from([(root, None, scope, None)]);
    while let Some((id, place, scope, chain)) = queue.pop_front() {
        match &graph.nodes[id] {
            Node::Leaf(_) => {}
            Node::Arr(items) => {
                for (at, item) in items.iter().enumerate() {
                    queue.push_back((*item, Some((id, at)), Rc::clone(&scope), chain.clone()));
                }
            }
            Node::Obj(_) => {
                let Some(reference) = graph.member(id, "$ref")? else {
                    let scope = graph.scope(id, &scope)?;
                    for (at, (_, value)) in graph.members(id)?.iter().enumerate() {
                        queue.push_back((*value, Some((id, at)), Rc::clone(&scope), chain.clone()));
                    }
                    continue;
                };
                let Node::Leaf(J::Str(reference)) = &graph.nodes[reference] else {
                    return Err(Bad);
                };
                let reference = reference.clone().canonical();
                let name = reference.raw().rsplit('/').next().unwrap_or_default().to_owned();
                if Chain::has(&chain, &name) {
                    continue;
                }
                let Some(target) = Scope::get(&scope, &name) else { continue };
                if matches!(graph.nodes[target], Node::Leaf(J::Null)) {
                    continue;
                }
                copied += graph.size(target);
                if copied > MAX_COPIED {
                    return Err(Bad);
                }
                let scope = graph.scope(target, &scope)?;
                let mut new = graph.copy(target, 0)?;
                match place {
                    Some((parent, at)) => match graph.nodes.get_mut(parent) {
                        Some(Node::Arr(items)) => items[at] = new,
                        Some(Node::Obj(members)) => members[at].1 = new,
                        _ => return Err(Bad),
                    },
                    None => {
                        graph.nodes.swap(root, new);
                        new = root;
                    }
                }
                let chain = Some(Rc::new(Chain { name, outer: chain }));
                queue.push_back((new, place, scope, chain));
            }
        }
    }
    graph.unload(root, 0)
}

// --- the other steps, in Python's order -------------------------------------------------------

/// Nested schemas under `properties` and `items`. Python calls `.values()` and `.get()` on them.
fn children<'s, 'a>(members: &'s mut Members<'a>) -> R<Vec<&'s mut J<'a>>> {
    let mut found = Vec::new();
    let mut last = None;
    for (key, value) in members {
        match (key.raw(), value) {
            ("properties" | "items", J::Null) => {}
            ("properties", J::Obj(properties)) => {
                found.extend(properties.iter_mut().map(|(_, value)| value));
            }
            ("properties", _) => return Err(Bad),
            ("items", value) => last = Some(value),
            _ => {}
        }
    }
    found.extend(last);
    Ok(found)
}

/// `convert_anyof_null_to_nullable`.
fn nullable(schema: &mut J<'_>, depth: usize) -> R<()> {
    let J::Obj(members) = schema else { return Err(Bad) };
    if depth > MAX_DEPTH {
        return Err(Bad);
    }
    match find_mut(members, ANY_OF) {
        None | Some(J::Null) => {}
        Some(J::Arr(branches)) => drop_nulls(branches)?,
        // Python walks the names or characters, and finds nothing to do.
        Some(J::Obj(names)) if !names.is_empty() && names.iter().all(|(k, _)| !k.is_empty()) => {}
        Some(J::Str(text)) if !text.is_empty() => {}
        Some(_) => return Err(Bad),
    }
    for child in children(members)? {
        nullable(child, depth + 1)?;
    }
    Ok(())
}

fn drop_nulls(branches: &mut Vec<J<'_>>) -> R<()> {
    let is_null = |branch: &J<'_>| match branch {
        J::Obj(members) => find(members, "type").is_some_and(|kind| kind.is("null")),
        _ => false,
    };
    // Python removes from the list it walks, so the branch after each removed one is skipped.
    let mut gone = vec![false; branches.len()];
    let mut skipped = Vec::<(u64, usize)>::new();
    let mut at = 0;
    while at < branches.len() {
        if is_null(&branches[at]) {
            // `list.remove` takes the first equal one, which can be one that was skipped.
            let digest = if skipped.is_empty() { 0 } else { branches[at].digest() };
            let first =
                skipped.iter().position(|(d, i)| *d == digest && branches[*i].same(&branches[at]));
            match first {
                Some(place) => {
                    gone[skipped.remove(place).1] = true;
                    skipped.push((digest, at));
                }
                None => gone[at] = true,
            }
            at += 1;
            if branches.get(at).is_some_and(is_null) {
                skipped.push((branches[at].digest(), at));
            }
        } else {
            match &mut branches[at] {
                J::Obj(members) if members.is_empty() => set(members, "type", s("object")),
                J::Obj(_) => {}
                J::Str(text) if !text.is_empty() => {}
                J::Arr(items) if !items.is_empty() => {}
                _ => return Err(Bad),
            }
        }
        at += 1;
    }
    let mut gone = gone.into_iter();
    let before = branches.len();
    branches.retain(|_| !gone.next().unwrap_or(false));
    if branches.is_empty() {
        return Err(Bad);
    }
    if branches.len() < before {
        for branch in branches {
            let J::Obj(members) = branch else { return Err(Bad) };
            set(members, "nullable", J::Bool(true));
        }
    }
    Ok(())
}

/// The size of a copy, for the limit Python lacks here.
fn size(value: &J<'_>) -> usize {
    match value {
        J::Obj(members) => 2 + members.iter().map(|(k, v)| k.len() + 4 + size(v)).sum::<usize>(),
        J::Arr(items) => 2 + items.iter().map(|item| size(item) + 1).sum::<usize>(),
        leaf => leaf_size(leaf),
    }
}

/// `_convert_schema_types`: a list of types becomes `anyOf`.
fn types(schema: &mut J<'_>, depth: usize, copied: &mut usize) -> R<()> {
    if depth > MAX_DEPTH {
        return Err(Bad);
    }
    let J::Obj(members) = schema else { return Ok(()) };
    if let Some(J::Arr(list)) = find_mut(members, "type") {
        if list.len() == 1 {
            let only = list.remove(0);
            set(members, "type", only);
        } else if list.len() > 1 {
            let list = std::mem::take(list);
            let branch = |kind: &J<'_>| kind.is("object") || kind.is("array");
            let moved: Vec<_> = BRANCH_FIELDS
                .iter()
                .filter_map(|name| Some((*name, find(members, name)?.clone())))
                .collect();
            let cost: usize = moved.iter().map(|(_, value)| size(value)).sum();
            let mut any_of = Vec::new();
            for kind in list.iter().filter(|kind| matches!(kind, J::Str(_))) {
                let mut item = obj([("type", kind.clone())]);
                if branch(kind) {
                    // Nested lists of types double each other. Python has no limit and hangs.
                    *copied += cost;
                    if *copied > MAX_COPIED {
                        return Err(Bad);
                    }
                    moved.iter().for_each(|(name, value)| item.put(name, value.clone()));
                }
                any_of.push(item);
            }
            if list.iter().any(branch) {
                members.retain(|(key, _)| !BRANCH_FIELDS.contains(&key.raw()));
            }
            set(members, ANY_OF, J::Arr(any_of));
            pop(members, "type");
        }
    }
    for (key, value) in members {
        match (key.raw(), value) {
            ("properties", J::Obj(properties)) => {
                for (_, value) in properties {
                    types(value, depth + 1, copied)?;
                }
            }
            ("items", value) => types(value, depth + 1, copied)?,
            (ANY_OF, J::Arr(branches)) => {
                for branch in branches {
                    types(branch, depth + 1, copied)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `_fix_enum_empty_strings`: Gemini takes no empty string in an enum.
fn blank_enums(schema: &mut J<'_>, depth: usize) -> R<()> {
    let J::Obj(members) = schema else { return Err(Bad) };
    if depth > MAX_DEPTH {
        return Err(Bad);
    }
    if let Some(J::Arr(values)) = find_mut(members, "enum") {
        for value in values {
            if matches!(value, J::Str(text) if text.is_empty()) {
                *value = J::Null;
            }
        }
    }
    for child in children(members)? {
        blank_enums(child, depth + 1)?;
    }
    Ok(())
}

/// ASCII is enough: no other letter becomes one of `string` or `array` in lower case.
fn kind_is(schema: &[(Str<'_>, J<'_>)], kind: &str) -> bool {
    matches!(find(schema, "type"), Some(J::Str(text)) if text.decode().eq_ignore_ascii_case(kind))
}

/// `_fix_enum_types`: only strings can have an enum.
fn enums(schema: &mut J<'_>, depth: usize) -> R<()> {
    if depth > MAX_DEPTH {
        return Err(Bad);
    }
    let J::Obj(members) = schema else { return Ok(()) };
    if matches!(find(members, "enum"), Some(J::Arr(_))) {
        let in_branch = || match find(members, ANY_OF) {
            Some(J::Arr(branches)) => {
                branches.iter().any(|b| matches!(b, J::Obj(branch) if kind_is(branch, "string")))
            }
            _ => false,
        };
        if !kind_is(members, "string") && !in_branch() {
            pop(members, "enum");
        }
    }
    for child in children(members)? {
        enums(child, depth + 1)?;
    }
    if let Some(J::Arr(branches)) = find_mut(members, ANY_OF) {
        for branch in branches.iter_mut().filter(|branch| matches!(branch, J::Obj(_))) {
            enums(branch, depth + 1)?;
        }
    }
    Ok(())
}

/// `process_items`: an array needs `items`. Python also looks at defaults and examples.
fn items(schema: &mut J<'_>, depth: usize) -> R<()> {
    if depth > MAX_DEPTH {
        return Err(Bad);
    }
    let J::Obj(members) = schema else { return Ok(()) };
    if kind_is(members, "array") {
        let missing = match find(members, "items") {
            None => true,
            Some(J::Obj(items)) => items.is_empty(),
            Some(_) => false,
        };
        if missing {
            set(members, "items", obj([("type", s("object"))]));
        }
    }
    for (_, value) in members {
        match value {
            J::Obj(_) => items(value, depth + 1)?,
            J::Arr(list) => {
                for item in list.iter_mut().filter(|item| matches!(item, J::Obj(_))) {
                    items(item, depth + 1)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `add_object_type`. Its depth is bounded by [`items`].
fn object_types(schema: &mut J<'_>) -> R<()> {
    let J::Obj(members) = schema else { return Err(Bad) };
    let typed = ["type", ANY_OF, "oneOf", "allOf"];
    if !members.iter().any(|(key, _)| typed.contains(&key.raw())) {
        set(members, "type", s("object"));
    }
    if let Some(full) = find(members, "properties").filter(|p| !matches!(p, J::Null)).map(J::truthy)
    {
        if matches!(find(members, "required"), Some(J::Null)) {
            pop(members, "required");
        }
        if !full {
            pop(members, "properties");
            pop(members, "required");
        }
        set(members, "type", s("object"));
    }
    for child in children(members)? {
        object_types(child)?;
    }
    for (key, value) in members {
        if let (ANY_OF | "oneOf" | "allOf", J::Arr(branches)) = (key.raw(), value) {
            for branch in branches.iter_mut().filter(|branch| matches!(branch, J::Obj(_))) {
                object_types(branch)?;
            }
        }
    }
    Ok(())
}

/// `filter_schema_fields`: keep what Gemini knows. Next to `anyOf` it allows nothing else.
fn filter(schema: J<'_>) -> R<J<'_>> {
    let J::Obj(mut members) = schema else { return Ok(schema) };
    if find(&members, ANY_OF).is_some_and(J::truthy) {
        let text = |name| find(&members, name).filter(|text| text.truthy()).cloned();
        let notes = [("title", text("title")), ("description", text("description"))];
        let mut any_of = pop(&mut members, ANY_OF).ok_or(Bad)?;
        if let J::Arr(branches) = &mut any_of
            && branches.iter().all(|branch| matches!(branch, J::Obj(_)))
        {
            for branch in branches {
                for (name, note) in &notes {
                    note.iter().for_each(|note| branch.put(name, note.clone()));
                }
            }
        }
        members = vec![(Str::lit(ANY_OF), any_of)];
    }
    let mut kept = Members::with_capacity(members.len());
    for (key, value) in members {
        let value = match (key.raw(), value) {
            ("properties", J::Obj(properties)) => J::Obj(
                properties
                    .into_iter()
                    .map(|(key, value)| Ok((key, filter(value)?)))
                    .collect::<R<_>>()?,
            ),
            ("format", value) => {
                if !value.hashable() {
                    return Err(Bad);
                }
                if !value.is("enum") && !value.is("date-time") {
                    continue;
                }
                value
            }
            ("items", value) => filter(value)?,
            (ANY_OF, J::Arr(branches)) => {
                J::Arr(branches.into_iter().map(filter).collect::<R<_>>()?)
            }
            (ANY_OF, value) => value,
            (name, value) if FIELDS.contains(&name) => value,
            _ => continue,
        };
        kept.push((key, value));
    }
    Ok(J::Obj(kept))
}

/// The caller's schema of a strict response format, unchanged. Nested rules are the provider's.
pub(super) fn closed<'j, 'a>(format: &'j J<'a>) -> R<&'j J<'a>> {
    let spec = format.at("json_schema")?;
    let schema = spec.at("schema")?;
    let named = |value: &J<'_>, names: &[&str]| -> R<bool> {
        let members = value.members()?;
        Ok(members.len() == names.len() && only(members, names))
    };
    let good = named(format, &["type", "json_schema"])?
        && format.at("type")?.is("json_schema")
        && named(spec, &["name", "strict", "schema"])?
        && matches!(spec.at("strict")?, J::Bool(true))
        && {
            let name = spec.at("name")?.str()?.decode();
            (1..=64).contains(&name.len())
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }
        && schema.get("type")?.is_some_and(|kind| kind.is("object"))
        && matches!(schema.get("additionalProperties")?, Some(J::Bool(false)));
    if good { Ok(schema) } else { Err(Bad) }
}
