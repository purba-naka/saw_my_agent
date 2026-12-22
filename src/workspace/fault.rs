use super::*;

#[cfg(test)]
thread_local! {
    static FAILPOINT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Arms a one-shot failpoint for the current thread (tests only).
#[cfg(test)]
pub(crate) fn arm_failpoint(name: &'static str) {
    FAILPOINT.with(|f| f.set(Some(name)));
}

/// Test-only fault injection: fails once when `name` is armed on this
/// thread. Compiles to a no-op outside `cfg(test)`.
#[cfg(test)]
pub(crate) fn failpoint(name: &'static str) -> Result<()> {
    if FAILPOINT.with(|f| f.get()) == Some(name) {
        FAILPOINT.with(|f| f.set(None));
        return Err(Error::Operational(format!("failpoint {name}")));
    }
    Ok(())
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn failpoint(_name: &'static str) -> Result<()> {
    Ok(())
}
