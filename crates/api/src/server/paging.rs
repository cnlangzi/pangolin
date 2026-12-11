//! The paging of the list endpoints.
//!
//! A list endpoint answers with a **JSON array** — that shape does not
//! change when the caller asks for a page of it. The paging is two
//! **optional** query parameters, `limit` and `offset`, and it is
//! applied to the **view** — the `Vec` that is about to be serialized
//! — so the entries of a page are exactly the entries the answer
//! carries.
//!
//! The parameters are part of the request target, and the canonical
//! string signs the target **as it was sent**, query string included
//! (see [`crate::protocol::canonical`]), so a paged read travels down
//! the outbound channel without a change of the protocol.

use super::Ctx;
use crate::protocol::error::ApiError;

/// The paging parameters of one request.
///
/// Both parameters are optional: without them the page is the whole
/// list. A **missing** parameter is not an error — only a parameter
/// that is there and is not a valid integer is.
#[derive(Debug, Clone, Copy)]
pub struct Page {
    /// The most entries this page carries. `None` means "all of them".
    limit: Option<usize>,
    /// The entries this page skips. `None` means "none of them".
    offset: Option<usize>,
}

impl Page {
    /// Read and validate the `limit` / `offset` parameters.
    ///
    /// `limit` must be a positive integer and `offset` a non-negative
    /// one. A parameter that is not is a `422` naming the offending
    /// field — the same shape the `date` parameter of the raw log
    /// endpoints answers with.
    pub fn from_ctx(ctx: &Ctx<'_>) -> Result<Self, ApiError> {
        let limit = ctx
            .query_param("limit")
            .map(|raw| parse_limit(&raw))
            .transpose()?;
        let offset = ctx
            .query_param("offset")
            .map(|raw| parse_offset(&raw))
            .transpose()?;
        Ok(Self { limit, offset })
    }

    /// The slice of `items` this page is.
    ///
    /// An `offset` past the end of the list is an **empty** page: the
    /// caller has read to the end, which is not an error (see
    /// `an_offset_past_the_end_is_an_empty_page`).
    pub fn slice<'a, T>(&self, items: &'a [T]) -> &'a [T] {
        let offset = self.offset.unwrap_or(0).min(items.len());
        let rest = &items[offset..];
        match self.limit {
            Some(limit) => &rest[..limit.min(rest.len())],
            None => rest,
        }
    }
}

/// Parse the `limit` — a positive decimal integer.
///
/// A `limit` names how many entries the caller wants, so it has to be
/// at least one; a caller that wants nothing says so with an
/// `offset` past the end of the list.
fn parse_limit(raw: &str) -> Result<usize, ApiError> {
    match raw.trim().parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(ApiError::unprocessable(
            "limit_invalid",
            "the 'limit' parameter must be a positive integer",
            Some("limit"),
        )),
    }
}

/// Parse the `offset` — a non-negative decimal integer.
///
/// The value is parsed as an unsigned integer, so a negative offset
/// is rejected here.
fn parse_offset(raw: &str) -> Result<usize, ApiError> {
    match raw.trim().parse::<usize>() {
        Ok(n) => Ok(n),
        _ => Err(ApiError::unprocessable(
            "offset_invalid",
            "the 'offset' parameter must be a non-negative integer",
            Some("offset"),
        )),
    }
}

#[cfg(test)]
mod tests;
