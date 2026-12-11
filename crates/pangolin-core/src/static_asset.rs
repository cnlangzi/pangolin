//! Static-asset detection.
//!
//! The rate limiter counts *content* requests: a crawler that walks a
//! site's images has fetched nothing, so the limits must not treat it
//! as a content fetcher. This module answers the one question the
//! limiter needs — is this request target a static asset?
//!
//! The answer comes from the **extension of the path**. The response's
//! `Content-Type` would be the better source, but the limiter decides
//! before the backend is contacted, so no response header exists yet.
//! The path is read as it arrived, without percent-decoding.
//!
//! See `docs/design/rate-limit.md`.

/// The longest extension the comparison accepts, in bytes.
///
/// The list's longest extension is five bytes; the cap bounds the
/// stack buffer the comparison runs on, so a longer one is rejected
/// without being copied into it.
const MAX_EXTENSION_LEN: usize = 8;

/// The extensions that count as a static asset.
///
/// **One list, two readers** (issue #259): the rate limiter asks
/// [`is_static_asset_target`] whether a request target is a static
/// asset, and the edge cache asks the same question through
/// `cache.types`, whose default is this list. A second table would
/// drift from this one — the limiter would exempt a file the cache
/// stores, or the other way round — so the cache's default *is* this
/// list.
///
/// The list is **sorted**: [`is_static_asset_target`] binary-searches
/// it, and a search over an unsorted list silently misses. The
/// `the_extension_list_is_sorted` test pins the order.
pub const STATIC_ASSET_EXTENSIONS: &[&str] = &[
    "7z", "aac", "apng", "avi", "avif", "bmp", "bz2", "cjs", "css", "eot", "flac", "gif", "gz",
    "heic", "heif", "ico", "jfif", "jpeg", "jpg", "js", "m3u8", "m4a", "m4v", "map", "mjs", "mkv",
    "mov", "mp3", "mp4", "mpd", "oga", "ogg", "opus", "otf", "png", "rar", "svg", "tar", "tgz",
    "tif", "tiff", "ttf", "wasm", "wav", "weba", "webm", "webp", "woff", "woff2", "xz", "zip",
];

/// Whether the request target is a static asset.
///
/// `target` is the request target as the client sent it — the path
/// plus the query string (`uri.path_and_query()`), not
/// percent-decoded.
///
/// The decision reads the extension of the **last path segment**: the
/// text after its last `.`. The query string takes no part in it, so
/// `/app.css?v=3` is a static asset while `/download?file=x.js` is
/// not. The comparison is case-insensitive.
///
/// A target without an extension, with an empty extension or with an
/// extension longer than [`MAX_EXTENSION_LEN`] is not a static asset.
///
/// The function allocates nothing: the extension is lower-cased into a
/// stack buffer and looked up in [`STATIC_ASSET_EXTENSIONS`] with a
/// binary search.
pub fn is_static_asset_target(target: &str) -> bool {
    lower_extension(target).is_some_and(|extension| {
        STATIC_ASSET_EXTENSIONS
            .binary_search(&extension.as_str())
            .is_ok()
    })
}

/// A lower-cased file extension, held in a fixed-size buffer.
///
/// The buffer is part of the value, so [`LowerExtension::as_str`]
/// borrows from the value and not from a stack frame that is already
/// gone — the extension can be returned to a caller without
/// allocating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowerExtension {
    buf: [u8; MAX_EXTENSION_LEN],
    len: usize,
}

impl LowerExtension {
    /// The extension, lower-cased.
    pub fn as_str(&self) -> &str {
        // The buffer only ever holds lower-cased ASCII.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

/// The extension of a request target's last path segment, lower-cased.
///
/// `None` when the target has no extension, with an empty one, or with
/// one longer than [`MAX_EXTENSION_LEN`].
///
/// The edge cache asks for the extension itself rather than for the
/// boolean: it compares the extension against the operator's
/// `cache.types` list, which may be wider or narrower than
/// [`STATIC_ASSET_EXTENSIONS`].
pub fn lower_extension(target: &str) -> Option<LowerExtension> {
    let path = match target.split_once('?') {
        Some((path, _query)) => path,
        None => target,
    };
    let segment = match path.rsplit_once('/') {
        Some((_dir, segment)) => segment,
        None => path,
    };
    let (_stem, extension) = segment.rsplit_once('.')?;
    if extension.is_empty() || extension.len() > MAX_EXTENSION_LEN {
        return None;
    }
    let mut buf = [0u8; MAX_EXTENSION_LEN];
    for (slot, byte) in buf.iter_mut().zip(extension.bytes()) {
        *slot = byte.to_ascii_lowercase();
    }
    Some(LowerExtension {
        buf,
        len: extension.len(),
    })
}

#[cfg(test)]
mod tests;
