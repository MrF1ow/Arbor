//! Which addresses a library may sync with: one table of every form, allowed and refused.

mod common;

use arbor_core::remote_address::{is_allowed, require_allowed, NOT_ALLOWED};
use arbor_core::ErrorKind;

/// Each row: what the form is, and the address. Every row is allowed.
const ALLOWED: &[(&str, &str)] = &[
    ("https", "https://example.com/team/library.git"),
    ("https with a port", "https://example.com:8443/team/library"),
    (
        "https with a user",
        "https://me@example.com/team/library.git",
    ),
    ("ssh", "ssh://git@example.com/team/library.git"),
    (
        "ssh with a port",
        "ssh://git@example.com:2222/team/library.git",
    ),
    (
        "https with an empty port",
        "https://example.com:/library.git",
    ),
    (
        "https with the highest port",
        "https://example.com:65535/library.git",
    ),
    ("ssh without a user", "ssh://example.com/team/library.git"),
    (
        "ssh with a bracketed address",
        "ssh://git@[2001:db8::1]:22/library.git",
    ),
    (
        "https with an encoded sign in the user",
        "https://me%40home@example.com/library.git",
    ),
    ("user@host:path", "git@example.com:team/library.git"),
    (
        "user@host:path, absolute path",
        "git@example.com:/srv/git/library.git",
    ),
    (
        "user@host:path, bracketed address",
        "git@[2001:db8::1]:team/library.git",
    ),
    ("an absolute path", "/srv/git/library.git"),
    (
        "an absolute path with dots in it",
        "/srv/git/../git/library.git",
    ),
    ("file with an absolute path", "file:///srv/git/library.git"),
];

/// Each row: what the form is, and the address. Every row is refused.
const REFUSED: &[(&str, &str)] = &[
    ("nothing", ""),
    ("only spaces", "   "),
    ("a relative path", "library.git"),
    ("a relative path with a folder", "remotes/library.git"),
    ("a path up and out", "../library.git"),
    ("the current folder", "./library.git"),
    ("the home folder", "~/library.git"),
    ("a bare host and path", "example.com:team/library.git"),
    ("http", "http://example.com/team/library.git"),
    ("git", "git://example.com/team/library.git"),
    ("ftp", "ftp://example.com/library.git"),
    ("rsync", "rsync://example.com/library.git"),
    ("git+ssh", "git+ssh://example.com/library.git"),
    ("ext", "ext::sh -c touch% /tmp/x"),
    ("ext without spaces", "ext::sh"),
    ("fd", "fd::17"),
    ("fd with a service", "fd::17/library.git"),
    ("any other helper", "foo::bar"),
    ("file with a host", "file://example.com/srv/library.git"),
    ("file with a relative path", "file://library.git"),
    ("file with one slash", "file:/srv/git/library.git"),
    ("file with nothing after it", "file://"),
    ("https with nothing after it", "https://"),
    ("https with no host", "https:///team/library.git"),
    ("ssh with nothing after it", "ssh://"),
    ("an upper-case scheme", "HTTPS://example.com/library.git"),
    (
        "a mixed-case ssh scheme",
        "Ssh://git@example.com/library.git",
    ),
    ("an option", "-oProxyCommand=touch /tmp/x"),
    ("an option as a path", "--upload-pack=touch x"),
    ("an option that is one word", "-x"),
    (
        "an https host that starts with a dash",
        "https://-example.com/library.git",
    ),
    (
        "an https user that starts with a dash",
        "https://-me@example.com/library.git",
    ),
    (
        "an ssh host that starts with a dash",
        "ssh://-oProxyCommand=x/library.git",
    ),
    (
        "an ssh user that starts with a dash",
        "ssh://-me@example.com/library.git",
    ),
    (
        "an ssh host that starts with a dash, after a user",
        "ssh://git@-example.com/library.git",
    ),
    (
        "a scp user that starts with a dash",
        "-me@example.com:library.git",
    ),
    (
        "a scp host that starts with a dash",
        "me@-example.com:library.git",
    ),
    (
        "an ssh host in brackets that starts with a dash",
        "ssh://[-oProxyCommand=x]/library.git",
    ),
    (
        "a scp host in brackets that starts with a dash",
        "git@[-oProxyCommand=x]:library.git",
    ),
    (
        "an ssh host whose dash is encoded",
        "ssh://%2DoProxyCommand=x/library.git",
    ),
    (
        "an ssh host whose dash is encoded in small letters",
        "ssh://git@%2doProxyCommand=x/library.git",
    ),
    (
        "an ssh host whose bracket and dash are encoded",
        "ssh://%5B%2DoProxyCommand=x%5D/library.git",
    ),
    (
        "an ssh host whose bracket is encoded in small letters",
        "ssh://%5b-oProxyCommand=x%5d/library.git",
    ),
    (
        "an ssh user whose dash is encoded",
        "ssh://%2Dme@example.com/library.git",
    ),
    (
        "a scp form whose last sign is before a dash",
        "x@y@-oProxyCommand=x:library.git",
    ),
    (
        "a scp form whose last sign is in brackets",
        "x@[y@-oProxyCommand=x]:library.git",
    ),
    ("a scp form with no path separator", "me@example.com"),
    ("a scp form with nothing after the colon", "me@example.com:"),
    ("a scp form with no user", "@example.com:library.git"),
    ("a scp form with no host", "me@:library.git"),
    (
        "a scp form whose user holds a slash",
        "a/b@example.com:library.git",
    ),
    (
        "a scp form after a scheme in capitals",
        "HTTPS://me@example.com:library.git",
    ),
    (
        "an https password with a slash in it",
        "https://me:hun/ter2@example.com/library.git",
    ),
    (
        "an ssh password with a slash in it",
        "ssh://me:hun/ter2@example.com/library.git",
    ),
    ("a port with a sign", "https://example.com:+443/library.git"),
    (
        "a port that is too high",
        "https://example.com:65536/library.git",
    ),
    (
        "a bracketed address with a port that is no number",
        "ssh://git@[2001:db8::1]:x/library.git",
    ),
    (
        "a bracketed address with text after it",
        "ssh://git@[2001:db8::1]x/library.git",
    ),
    ("a space in a path", "/srv/git/my library.git"),
    (
        "a space after a good address",
        "https://example.com/library.git ",
    ),
    (
        "a space before a good address",
        " https://example.com/library.git",
    ),
    ("a tab", "https://example.com/li\tbrary.git"),
    ("a line feed", "https://example.com/library.git\n"),
    (
        "a line feed between two good addresses",
        "/srv/a.git\n/srv/b.git",
    ),
    ("a carriage return", "/srv/git/library.git\r"),
    ("a NUL", "/srv/git/lib\0rary.git"),
    ("an escape", "https://example.com/\u{1b}[31mlibrary.git"),
    ("a no-break space", "/srv/git/my\u{a0}library.git"),
    ("a space in a host", "git@exa mple.com:library.git"),
];

#[test]
fn every_form_is_allowed_or_refused_as_the_table_says() {
    for (form, address) in ALLOWED {
        assert!(is_allowed(address), "{form}: {address:?} should be allowed");
        assert_eq!(
            require_allowed(address),
            Ok(()),
            "{form}: {address:?} should pass the entry"
        );
    }
    for (form, address) in REFUSED {
        assert!(
            !is_allowed(address),
            "{form}: {address:?} should be refused"
        );
        let error = require_allowed(address).expect_err(form);
        assert_eq!(error.kind, ErrorKind::Invalid, "{form}");
        assert_eq!(error.message, NOT_ALLOWED, "{form}");
    }
}

#[test]
fn the_entry_text_is_the_one_the_screen_shows() {
    assert_eq!(
        NOT_ALLOWED,
        "Only https, ssh and local paths can be a library remote."
    );
}

#[test]
fn the_refusal_text_never_holds_the_address() {
    // The entry's text is fixed: an address with a password in it can't reach a screen or a log
    // through it.
    let error = require_allowed("ext::curl -u me:hunter2 https://example.com").unwrap_err();
    assert!(!error.message.contains("hunter2"), "{}", error.message);
    let error = require_allowed("http://me:hunter2@example.com/x.git").unwrap_err();
    assert!(!error.message.contains("hunter2"), "{}", error.message);
}
