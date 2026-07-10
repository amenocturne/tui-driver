mod support;

use support::fixtures::{Fixture, binary_path, command};

#[test]
fn locates_every_fixture_and_launches_one() {
    let fixtures = [
        Fixture::PromptInput,
        Fixture::NonzeroExit,
        Fixture::ResizeReport,
        Fixture::BracketedPaste,
        Fixture::AnimatedRedraw,
        Fixture::CleanShutdown,
    ];
    for fixture in fixtures {
        assert!(binary_path(fixture).is_file());
    }

    let output = command(Fixture::AnimatedRedraw)
        .output()
        .expect("fixture should launch");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("animation:complete"));
}
