use contract::ErrorCode;
use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DomainError {
    pub code: ErrorCode,
    pub reason: &'static str,
    /// A message received across the Kotlin/Runtime bridge, when it is not a static literal.
    pub dynamic_reason: Option<String>,
    /// The operating-system error number behind this failure, when one was observed.
    pub os_error: Option<i32>,
    /// The step the peer that reported this failure names, when the failure crossed a process.
    pub peer_reason: Option<String>,
    pub transfer: Option<Transfer>,
}

/// How far a transfer had come when it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub received: u64,
    /// Known when the server announced it.
    pub total: Option<u64>,
}

impl DomainError {
    pub const fn new(code: ErrorCode, reason: &'static str) -> Self {
        Self {
            code,
            reason,
            dynamic_reason: None,
            os_error: None,
            peer_reason: None,
            transfer: None,
        }
    }

    /// Creates an error whose detail came from another process and therefore owns its text.
    pub fn new_owned(code: ErrorCode, reason: String) -> Self {
        Self {
            code,
            reason: "Runtime host reported an error",
            dynamic_reason: Some(reason),
            os_error: None,
            peer_reason: None,
            transfer: None,
        }
    }

    /// The dynamic bridge detail when present, otherwise the stable static reason.
    pub fn reason_text(&self) -> &str {
        self.dynamic_reason.as_deref().unwrap_or(self.reason)
    }

    pub const fn invalid(reason: &'static str) -> Self {
        Self::new(ErrorCode::InvalidArgument, reason)
    }

    /// An operating-system failure met at the step [reason] names. Exhausted descriptors,
    /// memory or storage are a resource limit at whatever step they surface.
    pub fn os(code: ErrorCode, reason: &'static str, error: &std::io::Error) -> Self {
        let os_error = error.raw_os_error();
        Self {
            code: if cfg!(any(target_os = "linux", target_os = "android"))
                && os_error.is_some_and(linux_resource_exhausted)
            {
                ErrorCode::ResourceLimit
            } else {
                code
            },
            reason,
            dynamic_reason: None,
            os_error,
            peer_reason: None,
            transfer: None,
        }
    }
}

/// ENOMEM, ENFILE, EMFILE, ENOSPC and EDQUOT, by Linux number; another platform's errno
/// is never read through them.
const fn linux_resource_exhausted(errno: i32) -> bool {
    matches!(errno, 12 | 23 | 24 | 28 | 122)
}

impl fmt::Display for DomainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.reason_text())
    }
}

impl std::error::Error for DomainError {}

#[cfg(test)]
mod tests {
    use super::DomainError;
    use contract::ErrorCode;

    #[test]
    fn owned_bridge_reasons_are_preserved_without_changing_static_reason_api() {
        let error = DomainError::new_owned(
            ErrorCode::PermissionDenied,
            "screen capture permission was not granted".to_owned(),
        );
        assert_eq!(error.reason_text(), "screen capture permission was not granted");
        assert_eq!(error.to_string(), "screen capture permission was not granted");
    }

    #[test]
    fn os_failures_keep_their_step_and_errno() {
        let error = DomainError::os(
            ErrorCode::ExecutionFailed,
            "cannot launch",
            &std::io::Error::from_raw_os_error(2),
        );
        assert_eq!(error.code, ErrorCode::ExecutionFailed);
        assert_eq!(error.reason, "cannot launch");
        assert_eq!(error.os_error, Some(2));
        let synthetic = DomainError::os(ErrorCode::IoError, "x", &std::io::Error::other("x"));
        assert_eq!(synthetic, DomainError::new(ErrorCode::IoError, "x"));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn exhausted_descriptors_or_storage_are_a_resource_limit() {
        for errno in [12, 23, 24, 28, 122] {
            let error = DomainError::os(
                ErrorCode::IoError,
                "x",
                &std::io::Error::from_raw_os_error(errno),
            );
            assert_eq!(error.code, ErrorCode::ResourceLimit);
            assert_eq!(error.os_error, Some(errno));
        }
    }
}
