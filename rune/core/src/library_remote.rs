//! The address a library syncs with, as git's own configuration gives it, and whether every
//! place a sync could send the library's files to is one [`crate::remote_address`] allows.
//!
//! Which remote a sync uses is v0.6.3's `sync_remote_name`: `arbor`, or `origin` when the two have
//! the same address (compared with the same trailing `/` and `.git` taken off). The worker pushes
//! to every address git has for that remote, not only the first one `git remote get-url` prints:
//! a `pushurl` takes the place of the `url`s for a push, and a second `url` is pushed to as well.
//! So the check reads each line of `git remote get-url --all <name>` and of
//! `git remote get-url --push --all <name>`. An address can hold a line feed, and those lists don't
//! tell it from the end of an address, so which remote it is comes from `git remote get-url <name>`,
//! read whole, as the worker reads it. Git does the rewriting (`url.<base>.insteadOf` and
//! `pushInsteadOf`), so what is judged is what git would connect to.
//!
//! Nothing is kept between two calls: git is asked every time, so an address that was changed
//! between two syncs, in the library's own config or in a file it includes, is seen by the next
//! one. A library with no `arbor` remote, or that is no git repository, has nothing to refuse.
//!
//! The answer costs four `git` processes (`get-url arbor`, `get-url origin`, and `get-url --all`
//! and `get-url --push --all` for the one that is used), or one when there is no `arbor` remote.

use std::path::Path;

use crate::git::Git;
use crate::remote_address::is_allowed;

/// The remote the worker syncs with unless `origin` has the same address.
pub const SYNC_REMOTE: &str = "arbor";
/// The remote the worker syncs with when it has the same address as `arbor`.
pub const ORIGIN: &str = "origin";

/// What the check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCheck {
    /// The library has no sync remote, so a sync has nowhere to go.
    NoRemote,
    /// Every address the sync remote can reach is allowed.
    Allowed,
    /// The first address that is not, as a message may show it: with what may be a
    /// user name or a password hidden and control characters written out.
    Refused(String),
    /// git did not answer (it could not be started, ran out of time or was stopped), so nothing
    /// is known about the remote. The text says why.
    Unknown(String),
}

/// What a refused sync says.
pub fn refusal_text(shown: &str) -> String {
    format!("This library's remote isn't allowed: {shown}")
}

/// The name of the remote the library at `root` syncs with, `None` when it has none. The error
/// says why git did not answer.
pub fn sync_remote(git: &Git, root: &Path) -> Result<Option<&'static str>, String> {
    Ok(remote_and_address(git, root)?.map(|(name, _)| name))
}

/// The sync remote and its first address, whole.
fn remote_and_address(git: &Git, root: &Path) -> Result<Option<(&'static str, String)>, String> {
    let first = |name| printed(git, root, &["remote", "get-url", name]);
    let Some(arbor) = first(SYNC_REMOTE)? else {
        return Ok(None);
    };
    // v0.6.3 reads an address with `.strip()`, and none at all when that is empty.
    if python_strip(&arbor).is_empty() {
        return Ok(None);
    }
    Ok(Some(match first(ORIGIN)? {
        Some(origin)
            if !python_strip(&origin).is_empty()
                && same_address(python_strip(&arbor), python_strip(&origin)) =>
        {
            (ORIGIN, origin)
        }
        _ => (SYNC_REMOTE, arbor),
    }))
}

/// Reads the sync remote of the library at `root` (an absolute path) with `git`, and judges every
/// address it can reach.
pub fn check(git: &Git, root: &Path) -> RemoteCheck {
    let (name, first) = match remote_and_address(git, root) {
        Ok(Some(found)) => found,
        Ok(None) => return RemoteCheck::NoRemote,
        Err(why) => return RemoteCheck::Unknown(why),
    };
    // Whole, so one with a line feed in it is refused whatever its lines are.
    if let Some(shown) = refused(&[first]) {
        return RemoteCheck::Refused(shown);
    }
    for list in [
        &["remote", "get-url", "--all", name][..],
        &["remote", "get-url", "--push", "--all", name],
    ] {
        let text = match printed(git, root, list) {
            Ok(Some(text)) => text,
            Ok(None) => {
                return RemoteCheck::Unknown(format!("git could not list the addresses of {name}"))
            }
            Err(why) => return RemoteCheck::Unknown(why),
        };
        // Split at line feeds only: `str::lines` would drop the carriage return of one that ends
        // a line, and a control character is a reason to refuse.
        let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        if let Some(shown) = refused(&lines) {
            return RemoteCheck::Refused(shown);
        }
    }
    RemoteCheck::Allowed
}

/// What `git` prints for `args`, without the line feed git ends it with: `None` when git says there
/// is no such remote (any failing exit, as for v0.6.3) or prints nothing, and the reason when git
/// could not be run to the end.
fn printed(git: &Git, root: &Path, args: &[&str]) -> Result<Option<String>, String> {
    let output = git.run(Some(root), args, &[]).map_err(|e| e.message)?;
    match output.code {
        Some(0) => {}
        Some(_) => return Ok(None),
        None => return Err("git was ended by a signal".to_string()),
    }
    let text = output.stdout_lossy();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(text.strip_suffix('\n').unwrap_or(&text).to_string()))
}

/// v0.6.3's `_normalize_remote_url`: a trailing `/`, then a trailing `.git`, taken off.
fn same_address(a: &str, b: &str) -> bool {
    fn normal(url: &str) -> &str {
        let url = url.strip_suffix('/').unwrap_or(url);
        url.strip_suffix(".git").unwrap_or(url)
    }
    normal(a) == normal(b)
}

/// Python's `str.strip()`: it also takes off the four separators `U+001C` to `U+001F`, which Rust
/// does not count as white space.
fn python_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// The first of `addresses` (the lines git printed) that is not allowed, as a message may show it.
///
/// An address can hold a line feed, and then its lines are read as addresses of their own. So when
/// a later line has an `@`, this one may be the start of a password, and nothing of it is shown.
fn refused(addresses: &[String]) -> Option<String> {
    let at = addresses.iter().position(|address| !is_allowed(address))?;
    let may_be_cut = addresses[at + 1..].iter().any(|line| line.contains('@'));
    Some(if may_be_cut {
        HIDDEN.to_string()
    } else {
        shown(&addresses[at])
    })
}

/// What stands for a part of an address that is not shown.
const HIDDEN: &str = "***";

/// A refused address as a message or the log may show it: everything before its last `@` hidden but
/// a URL's scheme, and each control character written out, so an address can't break a line of the
/// log in two. A user name with no password is hidden too: in an address that is no known form,
/// nothing tells the two apart.
pub fn shown(address: &str) -> String {
    let mut line = String::with_capacity(address.len());
    for c in address.chars() {
        if c.is_control() {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    let Some(at) = line.rfind('@') else {
        return line;
    };
    let is_scheme = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    };
    let scheme = match line[..at].split_once("://") {
        Some((scheme, _)) if is_scheme(scheme) => &line[..scheme.len() + 3],
        _ => "",
    };
    format!("{scheme}{HIDDEN}{}", &line[at..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shown_address_hides_its_password_and_writes_out_control_characters() {
        assert_eq!(
            shown("http://me:hunter2@example.com/a.git"),
            "http://***@example.com/a.git"
        );
        assert_eq!(shown("../a\n\u{1b}[31m.git"), "../a\\n\\u{1b}[31m.git");
        for address in [
            "https://me:hunter2\r@example.com/a.git",
            "https://me:hun\rter2@example.com/a.git",
            "https://me:hunter2\u{7f}\t@example.com/a.git",
            "me:hunter2@example.com:a.git",
            "me:hunter2@x@example.com:a.git",
            "me:hun\rter2@example.com:a.git",
            "me:hunter2@example.com:a://b.git",
            "me:hun://ter2@example.com:a.git",
            "ter2@example.com/a.git",
            "https://me:hun/ter2@example.com/a.git",
            "https://me:hun@ter2@example.com/a.git",
        ] {
            let shown = shown(address);
            assert!(!shown.contains("hun") && !shown.contains("ter2"), "{shown}");
            assert!(shown.contains("***@example.com"), "{shown}");
        }
    }

    #[test]
    fn a_line_that_may_be_part_of_a_password_is_not_shown() {
        let lines = |text: &str| text.split('\n').map(str::to_string).collect::<Vec<_>>();
        for (text, shown) in [
            ("https://me:a\nhunter2\nb@example.com/a.git", Some("***")),
            ("https://me:hun\nter2@example.com/a.git", Some("***")),
            (
                "https://me:12\nter2@example.com/a.git",
                Some("***@example.com/a.git"),
            ),
            ("git@example.com:a.git\n../b.git", Some("../b.git")),
            ("git@example.com:a.git\nhttps://example.com/a", None),
        ] {
            assert_eq!(refused(&lines(text)).as_deref(), shown, "{text:?}");
        }
    }

    #[test]
    fn python_strips_four_separators_that_rust_keeps() {
        assert_eq!(python_strip("\u{1c} a \u{1f}"), "a");
        assert_eq!("\u{1c}a".trim(), "\u{1c}a");
    }

    #[test]
    fn the_same_address_is_read_as_v063_reads_it() {
        assert!(same_address("https://x/a.git", "https://x/a"));
        assert!(same_address("https://x/a.git/", "https://x/a"));
        assert!(same_address("https://x/a/", "https://x/a.git"));
        assert!(!same_address("https://x/a.git", "https://x/b.git"));
        // The slash comes off first, so `.git/` loses both and `/.git` only the `.git`.
        assert!(same_address("https://x/a.git/", "https://x/a"));
        assert!(!same_address("https://x/a/.git", "https://x/a"));
    }
}
