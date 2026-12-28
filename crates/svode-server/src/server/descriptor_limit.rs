use std::io::{self, Write};

const TARGET: libc::rlim_t = 4096;

pub(super) fn raise_for_owner() {
    // launchd directs stderr to demand.stderr or service.stderr.
    adjust(read_limit(), set_limit, io::stderr());
}

fn read_limit() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is writable for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(limit)
}

fn set_limit(limit: &libc::rlimit) -> io::Result<()> {
    // SAFETY: limit is initialized and valid for the duration of the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn adjust(
    current: io::Result<libc::rlimit>,
    set: impl FnOnce(&libc::rlimit) -> io::Result<()>,
    mut log: impl Write,
) {
    let mut limit = match current {
        Ok(limit) => limit,
        Err(error) => {
            let _ = writeln!(log, "Cannot read RLIMIT_NOFILE (target {TARGET}): {error}");
            return;
        }
    };
    let soft = limit.rlim_cur;
    let hard = limit.rlim_max;
    let desired = TARGET.min(hard);
    if soft < desired {
        limit.rlim_cur = desired;
        if let Err(error) = set(&limit) {
            let _ = writeln!(
                log,
                "Cannot raise RLIMIT_NOFILE from {soft} to {desired} (hard {hard}, target {TARGET}): {error}"
            );
            return;
        }
    }
    if hard < TARGET {
        let _ = writeln!(
            log,
            "RLIMIT_NOFILE capped by hard limit {hard} (initial soft {soft}, target {TARGET})"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(soft: libc::rlim_t, hard: libc::rlim_t) -> libc::rlimit {
        libc::rlimit {
            rlim_cur: soft,
            rlim_max: hard,
        }
    }

    #[test]
    fn only_raises_soft_limit_within_hard_limit() {
        for (soft, hard, expected) in [
            (256, libc::RLIM_INFINITY, Some(4096)),
            (4096, 8192, None),
            (8192, 8192, None),
            (256, 1024, Some(1024)),
            (256, 256, None),
        ] {
            let mut written = None;
            let mut log = Vec::new();
            adjust(
                Ok(limits(soft, hard)),
                |limit| {
                    written = Some((limit.rlim_cur, limit.rlim_max));
                    Ok(())
                },
                &mut log,
            );
            assert_eq!(written, expected.map(|value| (value, hard)));
            let log = String::from_utf8(log).unwrap();
            assert_eq!(log.lines().count(), usize::from(hard < TARGET));
            if hard < TARGET {
                assert!(log.contains(&format!("hard limit {hard}")));
            }
        }
    }

    #[test]
    fn reports_failures_once_and_continues() {
        let mut log = Vec::new();
        adjust(
            Err(io::Error::other("read failed")),
            |_| panic!("cannot set an unknown limit"),
            &mut log,
        );
        let message = String::from_utf8(log).unwrap();
        assert_eq!(message.lines().count(), 1);
        assert!(message.contains("read failed"));

        let mut log = Vec::new();
        adjust(
            Ok(limits(256, 1024)),
            |_| Err(io::Error::other("set failed")),
            &mut log,
        );
        let message = String::from_utf8(log).unwrap();
        assert_eq!(message.lines().count(), 1);
        for detail in ["256", "1024", "4096", "set failed"] {
            assert!(message.contains(detail));
        }
    }
}
