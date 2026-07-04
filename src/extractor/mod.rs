//! Extractor: turn a completed session's normalized messages into structured
//! signals (phase one, zero-token) that annotate the later LLM wiki ingest.
pub mod signals;
pub mod tiering;
pub mod overlap;
pub mod ingest;
