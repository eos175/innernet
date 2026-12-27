#[cfg(target_os = "linux")]
pub mod kernel;

#[cfg(target_os = "openbsd")]
pub mod openbsd;

pub mod userspace;

#[cfg(any(target_os = "android", feature = "embedded-boringtun"))]
pub mod embedded;

#[cfg(any(target_os = "android", feature = "embedded-boringtun"))]
pub mod embedded_dns;
