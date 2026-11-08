//! The repository: its file format ([`format`](mod@format)), signatures ([`sign`]) and transports ([`transport`]:
//! directory, HTTP(S), S3). Everything in it is static files, so any web server or bucket can host it.
pub mod format;
pub mod sign;
pub mod transport;

pub use transport::Repo;
