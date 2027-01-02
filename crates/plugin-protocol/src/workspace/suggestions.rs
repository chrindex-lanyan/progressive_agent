//! Rank only ordinary filenames already visible to the requesting workspace.
pub const SUGGESTION_SCAN_LIMIT: usize = 256;

/// Common prefixes and suffixes catch typos as well as an omitted filename
/// component. Return basenames only, never the host directory.
pub fn similar_file_names(missing: &str, names: impl Iterator<Item = String>) -> Vec<String> {
    let target = missing.to_ascii_lowercase();
    let len = target.chars().count();
    let extension = target
        .rsplit_once('.')
        .map_or(0, |(_, ext)| ext.chars().count() + 1);
    let mut ranked = Vec::new();
    for name in names {
        if name == missing
            || name.starts_with('.')
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
        {
            continue;
        }
        let other = name.to_ascii_lowercase();
        let width = other.chars().count();
        let prefix = target
            .chars()
            .zip(other.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = target
            .chars()
            .rev()
            .zip(other.chars().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let shared = (prefix + suffix).min(len.min(width));
        // A shared extension alone says little about identity.
        if (prefix > 0 || shared > extension) && 3 * shared >= 2 * len.max(width) {
            ranked.push((len.max(width) - shared, name));
        }
    }
    ranked.sort_unstable();
    ranked.into_iter().take(3).map(|(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestions_rank_once_by_filename_and_ignore_extension_only_matches() {
        let names = [
            "test_ipc_peer.cpp",
            "test_ipc_rpc_peek.cpp",
            "unrelated.cpp",
            "test_ipc_rpc_peer.cpp",
            "test_ipc_rpc_pear.cpp",
            "test_ipc_rpc_peers.cpp",
        ];
        assert_eq!(
            similar_file_names("test_ipc_rpc_peer.cpp", names.into_iter().map(String::from)),
            [
                "test_ipc_rpc_pear.cpp",
                "test_ipc_rpc_peek.cpp",
                "test_ipc_rpc_peers.cpp"
            ]
        );
        for (missing, actual) in [
            ("http11_server.cpp", "example_http11_server.cpp"),
            ("测试文档.txt", "测试文当.txt"),
        ] {
            assert_eq!(
                similar_file_names(missing, std::iter::once(actual.to_string())),
                [actual]
            );
        }
        assert!(
            similar_file_names(
                "x.cpp",
                ["a.cpp", ".x.cpp", "x.cpp/", "x.cpp\n"]
                    .into_iter()
                    .map(String::from)
            )
            .is_empty()
        );
    }
}
