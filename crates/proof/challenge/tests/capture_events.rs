//! Log capture when another global tracing subscriber was set first.
//!
//! The global subscriber is process-wide, so this runs in its own test binary.

use base_challenger::test_utils::CaptureEvents;
use tracing::subscriber::NoSubscriber;

#[test]
#[should_panic(expected = "another global tracing subscriber was set before its own")]
fn capture_requires_its_own_global_subscriber() {
    tracing::subscriber::set_global_default(NoSubscriber::default()).unwrap();
    CaptureEvents::install();
}
