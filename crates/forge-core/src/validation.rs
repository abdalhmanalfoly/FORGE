use std::fmt;

/// Structured validation error for V1.5 domain models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub kind: ValidationErrorKind,
    pub field: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationErrorKind {
    Empty,
    InvalidFormat,
    InvalidValue,
    OutOfRange,
    Duplicate,
    NotFound,
    Conflict,
}

impl ValidationError {
    pub fn new(kind: ValidationErrorKind, field: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            field,
            message: message.into(),
        }
    }
    pub fn empty(field: &'static str, message: impl Into<String>) -> Self {
        Self::new(ValidationErrorKind::Empty, field, message)
    }
    pub fn invalid_format(field: &'static str, message: impl Into<String>) -> Self {
        Self::new(ValidationErrorKind::InvalidFormat, field, message)
    }
    pub fn invalid_value(field: &'static str, message: impl Into<String>) -> Self {
        Self::new(ValidationErrorKind::InvalidValue, field, message)
    }
    pub fn out_of_range(field: &'static str, message: impl Into<String>) -> Self {
        Self::new(ValidationErrorKind::OutOfRange, field, message)
    }
    pub fn duplicate(field: &'static str, message: impl Into<String>) -> Self {
        Self::new(ValidationErrorKind::Duplicate, field, message)
    }
    pub fn not_found(field: &'static str, message: impl Into<String>) -> Self {
        Self::new(ValidationErrorKind::NotFound, field, message)
    }
    pub fn conflict(field: &'static str, message: impl Into<String>) -> Self {
        Self::new(ValidationErrorKind::Conflict, field, message)
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ValidationError {}

/// Collects validation errors.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ValidationErrors(pub Vec<ValidationError>);

impl ValidationErrors {
    pub fn new() -> Self {
        Self(Vec::new())
    }
    pub fn push(&mut self, err: ValidationError) {
        self.0.push(err);
    }
    pub fn extend(&mut self, other: ValidationErrors) {
        self.0.extend(other.0);
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn into_result(self) -> Result<(), Self> {
        if self.is_empty() { Ok(()) } else { Err(self) }
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, e) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, "; ")?;
            }
            write!(f, "{e}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

impl From<ValidationError> for ValidationErrors {
    fn from(value: ValidationError) -> Self {
        Self(vec![value])
    }
}

pub fn validate_non_empty(
    field: &'static str,
    value: &str,
    label: &str,
) -> Result<(), ValidationError> {
    if value.trim().is_empty() {
        return Err(ValidationError::empty(
            field,
            format!("{label} must not be empty"),
        ));
    }
    Ok(())
}

pub fn validate_identifier(
    field: &'static str,
    value: &str,
    label: &str,
) -> Result<(), ValidationError> {
    validate_non_empty(field, value, label)?;
    let bytes = value.as_bytes();
    if bytes.len() > 128 {
        return Err(ValidationError::invalid_format(
            field,
            format!("{label} must be at most 128 characters"),
        ));
    }
    let ok = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if !ok {
        return Err(ValidationError::invalid_format(
            field,
            format!("{label} contains invalid characters (allowed: ASCII letters/digits/-_:. )"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_non_empty_rejects_blank() {
        let err = validate_non_empty("name", "   ", "name").unwrap_err();
        assert_eq!(err.kind, ValidationErrorKind::Empty);
        assert_eq!(err.field, "name");
    }

    #[test]
    fn validate_identifier_accepts_allowed_chars() {
        validate_identifier("id", "planner-1_v2.0:alpha", "id").unwrap();
    }

    #[test]
    fn validate_identifier_rejects_invalid_chars() {
        let err = validate_identifier("id", "bad space", "id").unwrap_err();
        assert_eq!(err.kind, ValidationErrorKind::InvalidFormat);
    }

    #[test]
    fn validate_identifier_rejects_too_long() {
        let err = validate_identifier("id", &"a".repeat(129), "id").unwrap_err();
        assert_eq!(err.kind, ValidationErrorKind::InvalidFormat);
    }

    #[test]
    fn validation_errors_display_and_collect() {
        let mut errs = ValidationErrors::new();
        errs.push(ValidationError::empty("a", "a missing"));
        errs.push(ValidationError::duplicate("b", "b dup"));
        assert!(!errs.is_empty());
        let msg = errs.to_string();
        assert!(msg.contains("a: a missing"));
        assert!(msg.contains("b: b dup"));
    }
}
