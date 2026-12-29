//! Which addresses a library may sync with, judged in one place for the api entry and for the
//! bridge.
//!
//! Allowed, and nothing else:
//!
//! * `https://<host>/…` and `ssh://<host>/…`, with the scheme in lower case, which is how git
//!   itself names them (`GIT_ALLOW_PROTOCOL` and its transports compare the name as it is);
//! * `<user>@<host>:<path>`;
//! * an absolute local path;
//! * `file://` followed by an absolute path.
//!
//! Any white space or control character anywhere refuses an address, and so does a host or user
//! that starts with `-`, which a program would take for an option, in brackets or written `%2D`
//! too. A port is a number up to 65535 or empty: in `https://me:pass/word@host/…` git and the worker
//! read `me` as the host and `pass` as its port, so the password would be kept and shown as part of
//! a good address. A relative path, `ext::…`, `fd::…`, `http://`, `git://` and every other scheme
//! are refused. The judge reads the text and
//! nothing else: it makes no lookup and runs no program.

use crate::error::ApiError;

/// What an entry that was given a refused address answers with.
pub const NOT_ALLOWED: &str = "Only https, ssh and local paths can be a library remote.";

/// Whether `address` may be a library's remote.
pub fn is_allowed(address: &str) -> bool {
    if address.is_empty() || address.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some(rest) = address.strip_prefix("https://") {
        return is_network_address(rest);
    }
    if let Some(rest) = address.strip_prefix("ssh://") {
        return is_network_address(rest);
    }
    if let Some(rest) = address.strip_prefix("file://") {
        return rest.starts_with('/');
    }
    if address.starts_with('/') {
        return true;
    }
    is_user_host_path(address)
}

/// `Ok` for an allowed address, and `Invalid` with [`NOT_ALLOWED`] for any other. The text never
/// holds the address, which may hold a password.
pub fn require_allowed(address: &str) -> Result<(), ApiError> {
    if is_allowed(address) {
        Ok(())
    } else {
        Err(ApiError::invalid(NOT_ALLOWED))
    }
}

/// What follows `https://` or `ssh://`: `[user@]host[:port]` and then the path.
fn is_network_address(rest: &str) -> bool {
    let authority = rest.split('/').next().unwrap_or_default();
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    // The user may be `name:password`; only its first part is a name an option could imitate.
    let name_ok = user.is_none_or(|user| !starts_like_an_option(user));
    let (host_name, port) = host_and_port(host);
    name_ok && !host_name.is_empty() && !starts_like_an_option(host_name) && is_port(port)
}

/// Whether git would read `part`, a user or a host, as starting with `-`: it takes the bracket of
/// an address off a host and decodes `%2D` (and `%5B`, the bracket) in a URL.
fn starts_like_an_option(part: &str) -> bool {
    let mut rest = part;
    while let Some(inner) = rest
        .strip_prefix('[')
        .or_else(|| rest.strip_prefix("%5B"))
        .or_else(|| rest.strip_prefix("%5b"))
    {
        rest = inner;
    }
    ["-", "%2D", "%2d"]
        .iter()
        .any(|dash| rest.starts_with(dash))
}

/// The host, with the brackets of an address kept as they are, and what follows it: nothing, or a
/// `:` and the port.
fn host_and_port(host: &str) -> (&str, &str) {
    let end = if host.starts_with('[') {
        host.find(']').map(|end| end + 1)
    } else {
        host.find(':')
    };
    host.split_at(end.unwrap_or(host.len()))
}

/// Whether `text` is what may follow a host: nothing, a `:` alone, or a `:` and a port number.
fn is_port(text: &str) -> bool {
    let Some(port) = text.strip_prefix(':') else {
        return text.is_empty();
    };
    port.is_empty() || (port.chars().all(|c| c.is_ascii_digit()) && port.parse::<u16>().is_ok())
}

/// `<user>@<host>:<path>`: a user and a host with no `/` or `:` in them (a `/` before the colon
/// would make it a relative path) and a path that is not empty. A second `@` is refused: ssh takes
/// the host after the last one, so the host judged here would not be the one it goes to.
fn is_user_host_path(address: &str) -> bool {
    let Some((user, rest)) = address.split_once('@') else {
        return false;
    };
    if user.is_empty() || starts_like_an_option(user) || user.contains(['/', ':']) {
        return false;
    }
    let (host, path) = if rest.starts_with('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        let Some(path) = rest[end + 1..].strip_prefix(':') else {
            return false;
        };
        (&rest[..=end], path)
    } else {
        let Some((host, path)) = rest.split_once(':') else {
            return false;
        };
        (host, path)
    };
    !host.is_empty()
        && !starts_like_an_option(host)
        && !host.contains(['/', '@'])
        && !path.is_empty()
}
