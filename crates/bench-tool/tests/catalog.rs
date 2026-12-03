//! Structural invariants of [`bench_tool::ALL_TOOLS`]: unique names, architecture coverage,
//! lowercase SHA-256 digests, positive byte sizes, and version-anchored HTTPS download paths so
//! upstream unversioned "latest" URLs cannot silently rot when a vendor ships a new major version.

use std::collections::BTreeSet;

use bench_tool::ALL_TOOLS;

fn url_path(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .expect("every tool download URL must use https://");
    let (_, path) = rest
        .split_once('/')
        .expect("every tool download URL must include a path after the host");
    assert!(
        !path.is_empty(),
        "tool download URL path must not be empty: {url}"
    );
    path
}

fn is_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[test]
fn every_tool_spec_has_valid_digests_arches_and_versioned_https_urls() {
    let mut seen = BTreeSet::new();
    for tool in ALL_TOOLS {
        assert!(!tool.name.is_empty(), "tool name must be non-empty");
        assert!(
            seen.insert(tool.name),
            "tool name {} must appear at most once in ALL_TOOLS",
            tool.name
        );
        assert!(
            !tool.version.is_empty(),
            "tool {} must declare a non-empty version",
            tool.name
        );
        let major = tool
            .version
            .split(['.', 'b'])
            .next()
            .expect("version split always yields at least one segment");
        assert!(
            !major.is_empty(),
            "tool {} version {} must start with a major token",
            tool.name,
            tool.version
        );

        assert!(
            tool.asset_for("x86_64").is_some(),
            "tool {} must provide an x86_64 asset",
            tool.name
        );
        if tool.all_arches {
            assert!(
                tool.asset_for("aarch64").is_some(),
                "all_arches tool {} must provide an aarch64 asset",
                tool.name
            );
        }

        let mut arches = BTreeSet::new();
        for asset in tool.assets {
            assert!(
                matches!(asset.arch, "x86_64" | "aarch64"),
                "tool {} has unsupported asset arch {}",
                tool.name,
                asset.arch
            );
            assert!(
                arches.insert(asset.arch),
                "tool {} lists duplicate asset for {}",
                tool.name,
                asset.arch
            );
            assert!(
                is_sha256_hex(asset.sha256),
                "tool {} ({}) must pin a 64-char lowercase hex SHA-256",
                tool.name,
                asset.arch
            );
            assert!(
                asset.size > 0,
                "tool {} ({}) must pin a non-zero byte size",
                tool.name,
                asset.arch
            );
            let path = url_path(asset.url);
            assert!(
                path.contains(major),
                "tool {} ({}) URL path {:?} must include major version {:?} rather than an \
                 unversioned floating filename",
                tool.name,
                asset.arch,
                path,
                major
            );
        }
    }
}
