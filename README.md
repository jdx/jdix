# mise-pkg

A native package manager for [mise](https://mise.jdx.dev), in early development.

Version 0.0.1 provides one Rust library function for looking up Nix binary
cache metadata. Package installation and the CLI are still under development.

```rust
let path = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
let key = mise_pkg::narinfo_path(path).unwrap();
assert_eq!(key, "m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo");
```
