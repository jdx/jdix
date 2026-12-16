//! cargo run -p mise-pkg-brew --example inspect -- formula.json x86_64_linux zlib jq
//! Omit package names to count eligible formulae for one tag.
use mise_pkg_brew::Index;
use mise_pkg_core::{Availability, PackageRequest};

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let index = Index::from_reader(std::fs::File::open(args.next().expect("formula.json"))?)?;
    let tag = args.next().expect("bottle tag");
    let request = |name| PackageRequest {
        name,
        version: "latest".into(),
        outputs: vec![],
    };
    let group: Vec<_> = args.map(request).collect();
    if group.is_empty() {
        let mut count = 0;
        for name in index.names() {
            if let Availability::Available(_) = index.plan(&tag, &[request(name.into())])? {
                count += 1;
            }
        }
        println!("{tag}: {count}/{}", index.names().count());
    } else {
        println!("{:#?}", index.plan(&tag, &group)?);
    }
    Ok(())
}
