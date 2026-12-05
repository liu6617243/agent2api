use super::KERNEL_VERSION;

pub(super) struct Asset {
    pub name: &'static str,
    pub archive_sha256: &'static str,
    pub binary_sha256: &'static str,
}

pub(super) fn current() -> Option<Asset> {
    let (name, archive_sha256, binary_sha256) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => (
            "mihomo-windows-amd64-v1.19.34.zip",
            "f6b855de8722781caea62686f0301f89625fc558d48c1103ffdd98dad7f7f488",
            "3252ed9449c0e904fd07452b18366b90da77e14a5696e567de11d7839d6cf4b6",
        ),
        ("windows", "aarch64") => (
            "mihomo-windows-arm64-v1.19.34.zip",
            "076cb04a21377675bcf009b8d1dd83006ce2464aa537e37bce1faf6d3504f554",
            "aaec9e412c6dc5103bec026c697c9447e6001a55e0151e2cce0419837d357ce5",
        ),
        ("macos", "x86_64") => (
            "mihomo-darwin-amd64-v1.19.34.gz",
            "089b033be801ff365b6558851115238b443b237433aa0841bc3fa41ad75a3927",
            "47e7907accf265c611d7a16ff1e922b25c080bb18f42de7d51f6714ac52065f9",
        ),
        ("macos", "aarch64") => (
            "mihomo-darwin-arm64-v1.19.34.gz",
            "1a7a20eca63fbbaec90137717465bfde488d0db2a3a79b8fadebf9b2545b6e4c",
            "a55a9073f9b7b1fa596a82c034d2dae3407ec34732102b6e42c5513ce3033f34",
        ),
        ("linux", "x86_64") => (
            "mihomo-linux-amd64-v1.19.34.gz",
            "223fab877e5795ce780ba39902e5f0b1113c1256ae244a7160f1165e017e9ccc",
            "0a68807c7c93963bb66d07717fe0f3ac3945b422b525f8a1e19438d278d7ae11",
        ),
        ("linux", "aarch64") => (
            "mihomo-linux-arm64-v1.19.34.gz",
            "daaf78a6240a282cdfd75bcbf98fe321f6bd52765cc29e79f344191198f0b50f",
            "022da41e03ce70641a2f50c485b4f69ade8f1c7aeeece2cf1ec45c614a029441",
        ),
        _ => return None,
    };
    Some(Asset { name, archive_sha256, binary_sha256 })
}

pub fn download_url() -> Option<String> {
    current().map(|asset| format!(
        "https://github.com/MetaCubeX/mihomo/releases/download/{KERNEL_VERSION}/{}", asset.name,
    ))
}

pub fn release_url() -> String {
    format!("https://github.com/MetaCubeX/mihomo/releases/tag/{KERNEL_VERSION}")
}
