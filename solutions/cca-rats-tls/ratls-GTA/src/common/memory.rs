//! Owned confidential payloads are wiped on normal drop, errors and task cancellation.
//! Copies made by callers, the OS or dependency internals are outside this guarantee.
pub type SensitiveBytes = zeroize::Zeroizing<Vec<u8>>;
