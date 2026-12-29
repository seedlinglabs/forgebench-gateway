//! What every request builder shares.

use crate::node::Node;
use crate::text::{is_filled, quoted};
use bytes::Bytes;
use gw_types::text::is_printable;
use gw_types::{
    ApiRequest, AuthStyle, Body, Destination, GatewayError, Outbound, ReplyHead, Splice, Target,
};

pub(crate) type Refused<T> = Result<T, GatewayError>;

/// One request with everything a builder reads.
#[derive(Clone, Copy)]
pub(crate) struct Ask<'a> {
    pub(crate) req: &'a ApiRequest,
    pub(crate) target: &'a Target,
    pub(crate) body: Node<'a>,
}

/// Turns the provider's 2xx body into the client's.
pub(crate) type Answer = Box<dyn FnOnce(&ReplyHead, Bytes) -> Refused<crate::Reply> + Send>;

pub(crate) fn refuse<T>(message: impl Into<String>) -> Refused<T> {
    Err(GatewayError::unsupported(message))
}

pub(crate) fn check(ok: bool, message: &str) -> Refused<()> {
    if ok { Ok(()) } else { refuse(message) }
}

/// `_require` of `json_operations.py`.
pub(crate) fn require(ok: bool, field: &str) -> Refused<()> {
    if ok { Ok(()) } else { refuse(format!("Invalid or unsupported {field}")) }
}

/// A 2xx reply that can't be used. Python reports it like an error of the provider, without
/// advice against a retry. The reply may have been billed.
pub(crate) fn rejected(message: &str) -> GatewayError {
    GatewayError::provider(502, message)
}

impl<'a> Ask<'a> {
    pub(crate) fn get(self, name: &str) -> Option<Node<'a>> {
        self.body.get(name)
    }

    /// Every member is one of these, or `model`.
    pub(crate) fn only(self, fields: &[&[&str]]) -> bool {
        self.req
            .text
            .members()
            .all(|(name, _)| name == "model" || fields.iter().any(|some| some.contains(&name)))
    }

    /// `_options` of `json_operations.py`.
    pub(crate) fn options(self, fields: &[&str], positive: &[&str], flags: &[&str]) -> Refused<()> {
        require(self.only(&[fields, positive, flags]), "request fields")?;
        for name in positive {
            require(self.get(name).is_none_or(is_positive), name)?;
        }
        for name in flags {
            require(self.get(name).is_none_or(|n| n.bool().is_some()), name)?;
        }
        Ok(())
    }

    /// Visible ASCII, at least one character.
    pub(crate) fn has_key(self) -> bool {
        let key = self.target.key.expose();
        !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic())
    }

    pub(crate) fn has_names(self) -> bool {
        is_filled(&self.req.alias) && is_filled(&self.target.model)
    }

    /// `_text` of `json_operations.py`: spaces count as text.
    pub(crate) fn has_model_text(self) -> bool {
        !self.req.alias.is_empty() && !self.target.model.is_empty()
    }

    pub(crate) fn has_printable_names(self) -> bool {
        self.has_names() && is_printable(&self.req.alias) && is_printable(&self.target.model)
    }

    pub(crate) fn host(self) -> &'a str {
        match &self.target.destination {
            Destination::Customer { host } => host,
            _ => "",
        }
    }

    /// The client's body with the provider's model name.
    pub(crate) fn renamed(self, model: &str) -> Splice {
        let text = &self.req.text;
        let mut splice = Splice::new(text.bytes().clone());
        set_member(&mut splice, self.body, "model", quoted(model).into());
        splice
    }
}

/// Replace a member, or add it at the end of a nonempty object.
pub(crate) fn set_member(splice: &mut Splice, object: Node<'_>, name: &str, value: Bytes) {
    if let Some(old) = object.get(name) {
        splice.replace(old.span(), value);
        return;
    }
    let end = object.span().end.saturating_sub(1);
    let mut added = format!(",\"{name}\":").into_bytes();
    added.extend_from_slice(&value);
    splice.replace(end..end, added.into());
}

pub(crate) fn is_positive(node: Node<'_>) -> bool {
    node.int().is_some_and(|n| n > 0)
}

/// The one of these texts that a member holds.
pub(crate) fn choice(node: Node<'_>, options: &[&'static str]) -> Option<&'static str> {
    let text = node.text()?;
    options.iter().find(|option| **option == text).copied()
}

pub(crate) fn post(url: impl Into<String>, auth: AuthStyle, body: Body) -> Outbound {
    Outbound {
        url: url.into(),
        headers: vec![("content-type", "application/json".to_owned())],
        auth,
        body,
    }
}
