// Tests may use `miette::Report`.
#![allow(clippy::disallowed_types, clippy::disallowed_macros)]

use std::sync::Once;

mod add_tests;
mod audit_e2e_tests;
mod audit_tests;
mod common;
mod conda_pypi_map_tests;
mod develop_dependencies_tests;
mod global_tests;
mod init_tests;
mod install_filter_tests;
mod install_tests;
mod lock_tests;
mod lock_v6_platform_tests;
mod offline_tests;
mod project_tests;
mod pypi_constraint_tests;
mod pypi_tests;
mod search_tests;
mod solve_group_tests;
mod source_package_tests;
mod task_tests;
mod test_activation;
mod update_tests;
mod upgrade_tests;
mod virtual_package_detector_cli_tests;
mod virtual_package_detector_host_review_tests;
mod virtual_package_detector_tests;

/// Setup tracing for the test suite.
/// This function initializes the tracing subscriber with the environment
/// filter, enabling detailed logging for tests. It uses a `Once` to ensure that
/// the setup is performed only once, even if called multiple times during the
/// test run.
pub fn setup_tracing() {
    static TRACING_INIT: Once = Once::new();
    TRACING_INIT.call_once(|| {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_line_number(true)
            .with_file(true)
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
            .init();
    });
}
