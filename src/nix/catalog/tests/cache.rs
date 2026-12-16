//! Tiny, deterministic cache fixture for offline catalog bridge tests.
//! The Ed25519 test seed is `[7; 32]`.

pub(super) const ROOT: &str = "/nix/store/00000000000000000000000000000000-demo";

pub(super) const KEY: &str = "test:6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";

pub(super) const INFO: &str = "StorePath: /nix/store/00000000000000000000000000000000-demo\n\
URL: nar/04zwf782yjwnh3q6hz5izfd6jyip8kgw6g6yj43fiqhbyhdd0dqw.nar\n\
Compression: none\n\
FileHash: sha256:04zwf782yjwnh3q6hz5izfd6jyip8kgw6g6yj43fiqhbyhdd0dqw\n\
FileSize: 120\n\
NarHash: sha256:04zwf782yjwnh3q6hz5izfd6jyip8kgw6g6yj43fiqhbyhdd0dqw\n\
NarSize: 120\n\
References: \n\
Sig: test:DLXjzaxcgoytK7eV91dIFpON2SfC3n84f1y/+ByM8SHRVThEq2lDFuu0W5xfPt1OLE0FnlcISTj8/kZ2vW13Cw==\n";

pub(super) fn nar() -> Vec<u8> {
    fn string(out: &mut Vec<u8>, value: &[u8]) {
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value);
        out.resize(out.len().next_multiple_of(8), 0);
    }

    let mut out = Vec::new();
    for value in [
        &b"nix-archive-1"[..],
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"hello\n",
        b")",
    ] {
        string(&mut out, value);
    }
    out
}
