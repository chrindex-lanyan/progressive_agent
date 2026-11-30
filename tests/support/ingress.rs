//! The same public contract exercises an independently built ingress plugin.
use std::path::PathBuf;

pub fn executable() -> PathBuf {
    let path = std::env::var_os("PA_TEST_INGRESS_EXECUTABLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let test = std::env::current_exe().expect("test executable");
            test.parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(format!("webui{}", std::env::consts::EXE_SUFFIX))
        });
    assert!(
        path.is_absolute(),
        "test ingress executable must be absolute"
    );
    assert!(
        path.is_file(),
        "build the preset plugins first: cargo build --workspace --bins"
    );
    path
}
