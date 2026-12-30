//! The open file limit of the server and the otto daemon.
//!
//! launchd starts jobs with a soft limit of 256 descriptors. A terminal block takes about six in the server (its PTY
//! and pipes), so some forty of them, the hidden ones agents run commands in included, used it up: new
//! blocks, connections and state commits then failed until some closed.

/// Plenty for hundreds of blocks; macOS refuses more than `kern.maxfilesperproc`, and programs that close every
/// descriptor up to the limit stay fast.
const WANTED: u64 = 10_240;

/// Raises the soft limit to [`WANTED`] (or the hard limit); never lowers it. Shells inherit it.
pub fn raise() {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let mut limit = getrlimit(Resource::Nofile);
    let target = limit.maximum.map_or(WANTED, |hard| hard.min(WANTED));
    // `None` is unlimited.
    if limit.current.is_none_or(|soft| soft >= target) {
        return;
    }
    limit.current = Some(target);
    if let Err(error) = setrlimit(Resource::Nofile, limit) {
        eprintln!("silo: raising the open file limit to {target}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use rustix::process::{Resource, getrlimit, setrlimit};

    #[test]
    fn a_launchd_limit_is_raised() {
        let mut limit = getrlimit(Resource::Nofile);
        limit.current = Some(256);
        setrlimit(Resource::Nofile, limit).unwrap();
        super::raise();
        let expected = limit.maximum.map_or(super::WANTED, |hard| hard.min(super::WANTED));
        assert_eq!(getrlimit(Resource::Nofile).current, Some(expected));
    }
}
