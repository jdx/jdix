//! Derivations that official Nix 2.36.0 instantiated, each rebuilt from its
//! fields alone.

use super::*;

fn with_system<'a>(name: &'a str, system: &'a str, builder: &'a str) -> Derivation<'a> {
    Derivation {
        name,
        outputs: BTreeSet::from(["out"]),
        inputs: BTreeMap::new(),
        sources: BTreeSet::new(),
        system,
        builder,
        args: vec![system],
        env: BTreeMap::from([
            ("builder", builder),
            ("name", name),
            ("system", system),
            ("txt", system),
        ]),
    }
}

#[test]
fn any_text_without_quotes_or_backslashes_is_a_platform() {
    let long = "abcdefghij".repeat(10_000);
    let lines = "a\n".repeat(5000);
    for (name, system, drv, out) in [
        (
            "a-sys-x86_64-linux",
            "x86_64-linux",
            "vpag5cr6i3rlw94w72lnmjff1i1ld65p",
            "1wx42y5k21h1mjw5xfs6cf3yxsq3l88b",
        ),
        (
            "a-sys-aarch64-darwin",
            "aarch64-darwin",
            "5q2x1s9qhiqclckpajsc9mpj7s5qm146",
            "nvl26vanpma6fjq7mllqafmjvibyyrz4",
        ),
        (
            "a-sys-i686-linux",
            "i686-linux",
            "dhdlfirrhjvm3nd66h01hlpl6gcx5yxy",
            "pfhmlmg7a2bx2svfqf3jkvm61k711j5h",
        ),
        (
            "a-sys-builtin",
            "builtin",
            "8zajscw4kaw3bsk0lpfccg9zqpdm8xia",
            "pnw6ycn5wyw4g3x0kvgd4prn7009iv8w",
        ),
        (
            "a-sys-nonsense",
            "no-such-platform-9",
            "fp1knklqwc2cbpdx6l6x9l7d9bzp5p3i",
            "6abq3j1rsgz2flhp7489yb8mllp93sy8",
        ),
        (
            "a-sys-one-char",
            "a",
            "9d9c0avajqqhphhw5ba3yrmsw4pzxn0a",
            "g9k39kp1hg1wxls86pm0ph625c28172d",
        ),
        (
            "a-sys-uppercase",
            "X86_64-LINUX",
            "wbv7rs1q1qprpx7wh1p3jb6jpy4ydy5h",
            "n2gnkghz7sgscl3w72fmn000hs1zwawf",
        ),
        (
            "a-sys-space",
            "a b",
            "g6kx3lin0s5waxws2w9g7y402662jk2n",
            "hfhkkbml80qbj4phvml3fryqz3m0bcly",
        ),
        (
            "a-sys-only-space",
            " ",
            "wzfck2yqsqqvjcisiiajzrpwqyggfgnv",
            "q6rwkiqmc4l6751ki9xy5sfs63m8b5cf",
        ),
        (
            "a-sys-surrounding-spaces",
            " x86_64-linux ",
            "7ammrjzbmy4l0g181k1ii1m83p0xlyik",
            "b9yix1faqg0q9spil5fd2q24wr7dvykv",
        ),
        (
            "a-sys-slash",
            "a/b",
            "kl5wvf0vfj3ay2n5pds9gza2fc0wbj56",
            "ns78iav8584fc9bmmkflmjnrbw3z8w35",
        ),
        (
            "a-sys-slash-only",
            "/",
            "valxjqbd5l7yv6hnbhkf8bfpzayxji94",
            "1fyfkcv7g1d2ksx4d9x5xndhd9mjhbys",
        ),
        (
            "a-sys-comma",
            "a,b",
            "3v7h0rpzap5lq1v2rp9kaazgjb7kwx4x",
            "fnbl9zrwx14l8gwlvwrwnsfnbx401anp",
        ),
        (
            "a-sys-comma-list",
            "x86_64-linux,i686-linux",
            "pr9fcq7d4m6siljgrazl7xzm7yzf4kri",
            "v95x16i2934fln4rfrf2qna717jzgp0b",
        ),
        (
            "a-sys-square-brackets",
            "[a]",
            "g6h838hrb980x47a0qppnr6hxlf2i1sx",
            "w85bp9d51my7kjnvlq4j33rj55g9q0hv",
        ),
        (
            "a-sys-close-bracket",
            "a]",
            "zgy31ly1py89i1ajpp1jpb7f0bag41s1",
            "agiqm8lrajy0vkgxvwrbwiql15g3rymb",
        ),
        (
            "a-sys-parentheses",
            "(a)",
            "20cr9pky0jm0jjnsj3v4qbw04ffcwkj2",
            "2hb8grld33ckzki0cfk743l3yvmmv305",
        ),
        (
            "a-sys-braces",
            "{a}",
            "bwjc99jfz6ly2bz283f3rab5wkins2mm",
            "ccd1ga2qx3zcs4dpbxhxdfd3vk2nfzq2",
        ),
        (
            "a-sys-dollar",
            "$a'b`c",
            "9kpy6775r825pvr70957lszkdwf2l2fz",
            "m9sv32vqyfsj49rhnbvd06mbpqbmb5xg",
        ),
        (
            "a-sys-newline",
            "a\nb",
            "gcxh0zfk39kvz13ans192ay4xra3c9a4",
            "gh4v881rbb4qpk2lwaj67mrppcmxm8pb",
        ),
        (
            "a-sys-trailing-newline",
            "x86_64-linux\n",
            "823lci0cakb5zrrsrb9n42grsbzl97zh",
            "znyv00n00y4c9fd0kkbf4rh0bhy8wkby",
        ),
        (
            "a-sys-only-newline",
            "\n",
            "p6c1wj4dm32mb7371sr9p6rdp1apkllw",
            "0hfaz4mw1bmnf7vria1ah5f57dlb8ijn",
        ),
        (
            "a-sys-tab",
            "a\tb",
            "ahw38439c0yv0qfidjhc1qk053zm96p1",
            "s6b0gg0zawl2cnwayhijmwr2izrfxa00",
        ),
        (
            "a-sys-carriage-return",
            "a\rb",
            "k7sabnq55j29w94cgjw09r636s0qgpxd",
            "psww29idxd984vmxv94z8d9azm304b06",
        ),
        (
            "a-sys-crlf",
            "a\r\nb",
            "kri641928al4p13xxmgwa29ab1ggfl8b",
            "avhlllzngq3fr2r2mb7ix8qai97k93rb",
        ),
        (
            "a-sys-control-01",
            "a\u{1}b",
            "0sgxa1l8jjzgp2igklp2wcy1i3msy1ms",
            "ff9az81ywq8xrlk53bw2q1x8al4v7mml",
        ),
        (
            "a-sys-formfeed-vtab",
            "a\u{c}\u{b}b",
            "nqbhsphd4ksjpl2b3sv0azn1scpzjm6c",
            "54nzznv2qrdfj88vcnb87w1hid14g0sm",
        ),
        (
            "a-sys-del-7f",
            "a\u{7f}b",
            "57b94kca1qpj6k00x8ciz5py5q3xvvc5",
            "2ang7g42j9hybkjq23d1yzfy499a3s4p",
        ),
        (
            "a-sys-latin",
            "é",
            "21cycvp769j51j3x556p73xpb3aq6nz7",
            "n14mh650hxwwl88270v816675knah10b",
        ),
        (
            "a-sys-snowman-emoji",
            "☃😀",
            "33xm16kxdhshrnsbr9w043ljy98qvxqs",
            "spq6vv6gf9qmdsf49jrwkncn9ilbmlsw",
        ),
        (
            "a-sys-nbsp",
            "a\u{a0}b",
            "8bja9z0936c106hxwfs92zsrrxiyi8i5",
            "jfvib0c0hll3jraa5frpk3i2mb5p8l0n",
        ),
        (
            "a-sys-long-100000",
            &long,
            "bw4jajal0a42x3imqvlklxcvr89hkhhq",
            "j9s0n9796vp7rdf69g1ngiplj227zjrm",
        ),
        (
            "a-sys-long-newlines",
            &lines,
            "4an6wm0r6s90mndwnmslrkslf7cwbm52",
            "26i4vsn3hb5awprvcb2b83cjncmgpnav",
        ),
    ] {
        let builder = format!("/b{system}");
        let computed = with_system(name, system, &builder).compute().unwrap();
        assert_eq!(computed.drv_path, format!("/nix/store/{drv}-{name}.drv"));
        assert_eq!(computed.outputs["out"], format!("/nix/store/{out}-{name}"));
    }
}

#[test]
fn the_platform_is_the_only_field_without_escapes() {
    let computed = with_system("a-sys-newline", "a\nb", "/ba\nb")
        .compute()
        .unwrap();
    assert_eq!(
        computed.aterm,
        concat!(
            r#"Derive([("out","/nix/store/gh4v881rbb4qpk2lwaj67mrppcmxm8pb-a-sys-newline","","")],[],[],"a"#,
            "\n",
            r#"b","/ba\nb",["a\nb"],[("builder","/ba\nb"),("name","a-sys-newline"),"#,
            r#"("out","/nix/store/gh4v881rbb4qpk2lwaj67mrppcmxm8pb-a-sys-newline"),"#,
            r#"("system","a\nb"),("txt","a\nb")])"#,
        )
    );
    // Fixed outputs and structured attributes write it the same way.
    let mut fixed = with_system("a-sysval-fixed-newline", "a\nb", "/b");
    fixed.args.clear();
    fixed.env.remove("txt");
    let sri = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    fixed.env.extend([
        ("outputHash", sri),
        ("outputHashAlgo", "sha256"),
        ("outputHashMode", "recursive"),
    ]);
    let hash = FixedHash::parse(sri, Some("sha256"), Some("recursive")).unwrap();
    assert_eq!(
        fixed.compute_fixed(hash).unwrap().drv_path,
        "/nix/store/ssljs39l0c7sana50mrcd46ivgg4djc9-a-sysval-fixed-newline.drv"
    );
    let mut structured = with_system("a-sysval-structured-newline", "a\nb", "/b");
    structured.args.clear();
    structured.env = BTreeMap::from([(
        "__json",
        r#"{"builder":"/b","name":"a-sysval-structured-newline","system":"a\nb"}"#,
    )]);
    let computed = structured.compute().unwrap();
    assert_eq!(
        computed.drv_path,
        "/nix/store/bi0gzdh9kzqc2hmjabgrx4vfs83gm4x4-a-sysval-structured-newline.drv"
    );
    assert_eq!(
        computed.outputs["out"],
        "/nix/store/jkgrnn4jhn7cn8jq0c6ps5vr1344p51a-a-sysval-structured-newline"
    );
}

#[test]
fn an_input_is_hashed_with_its_raw_platform() {
    let mut up = with_system("a-up", "a\nb", "/b");
    up.args.clear();
    up.env.remove("txt");
    let up = up.compute().unwrap();
    assert_eq!(
        identity::hex(&up.input_hash),
        "7beba5b0abfa0ff94c9a84f3a69dd87b8de309d39b02e4926cd882767ce8f15e"
    );
    let mut user = with_system("a-user", "a\tb", "/b");
    user.args.clear();
    user.env.remove("txt");
    user.env.insert("dep", &up.outputs["out"]);
    user.inputs.insert(
        &up.drv_path,
        Input {
            input_hash: up.input_hash,
            outputs: BTreeSet::from(["out"]),
        },
    );
    let user = user.compute().unwrap();
    assert_eq!(
        user.drv_path,
        "/nix/store/xdamwpp8nqhzldcd5jv43i8fn7rzlmsb-a-user.drv"
    );
    assert_eq!(
        user.outputs["out"],
        "/nix/store/509m54bshnlvwr7hhvskh36i7y62vab8-a-user"
    );
}

#[test]
fn a_platform_nix_could_not_read_back_is_refused() {
    let hash = FixedHash::Flat([0; 32]);
    for system in [
        "",
        "\"",
        "a\"b",
        "a\"",
        "x86_64-linux\",\"/b\",[],[(\"name\",\"q\")])",
        "\\",
        "a\\b",
        "a\\nb",
        "a\\\"b",
        "a\0b",
    ] {
        let drv = with_system("a-sys", system, "/b");
        assert!(drv.compute().is_err(), "{system:?}");
        assert!(drv.compute_fixed(hash).is_err(), "{system:?}");
    }
}

/// Merging is for the output path only. The file names every input.
#[test]
fn equivalent_inputs_stay_apart_in_the_file() {
    let first = "/nix/store/3hprk0d558q2bnd3y01k7bdm960mmzaa-mid.drv";
    let second = "/nix/store/i68vgyp5siackhdjy8j3j1im7rayrq5s-mid.drv";
    let input_hash =
        identity::decode_hex("460aaa9bd2c19862ba5261b164c62a0745f71e10bd506c365dbe766825db13da")
            .unwrap();
    let mut drv = with_system("u", "x86_64-linux", "/b");
    drv.args.clear();
    drv.env.remove("txt");
    drv.env.insert(
        "deps",
        "/nix/store/my22df94pgm5j4qlazkdzmll2piiy4l5-mid \
         /nix/store/1jd7zswwfgbdkcghxj0dfx5rvr1hk0na-mid-dev",
    );
    for (path, output) in [(first, "out"), (second, "dev")] {
        let outputs = BTreeSet::from([output]);
        drv.inputs.insert(
            path,
            Input {
                input_hash,
                outputs,
            },
        );
    }
    assert_eq!(
        drv.masked_inputs(),
        r#"[("460aaa9bd2c19862ba5261b164c62a0745f71e10bd506c365dbe766825db13da",["dev","out"])]"#
    );
    let computed = drv.compute().unwrap();
    assert!(
        computed
            .aterm
            .contains(&format!(r#"[("{first}",["out"]),("{second}",["dev"])]"#))
    );
    assert_eq!(
        computed.drv_path,
        "/nix/store/wgk14frwzcka90k5zgq3mfcyy7nsd4kl-u.drv"
    );
    assert_eq!(
        computed.outputs["out"],
        "/nix/store/ca24x4g3rl3xj3hy5j5dppdpj0i669d0-u"
    );
}

const OUT_AND_DEV: &str = "/nix/store/my22df94pgm5j4qlazkdzmll2piiy4l5-mid \
                           /nix/store/1jd7zswwfgbdkcghxj0dfx5rvr1hk0na-mid-dev";

/// A derivation without inputs and arguments.
fn plain<'a>(name: &'a str, outputs: &[&'a str]) -> Derivation<'a> {
    let mut drv = with_system(name, "x86_64-linux", "/b");
    drv.outputs = outputs.iter().copied().collect();
    drv.args.clear();
    drv.env.remove("txt");
    drv
}

/// A fixed-output derivation. `arg` changes the `.drv` file but not the output.
fn source(arg: &str) -> ComputedFixed {
    let sri = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let mut drv = plain("src", &["out"]);
    drv.args.push(arg);
    drv.env.extend([
        ("outputHash", sri),
        ("outputHashAlgo", "sha256"),
        ("outputHashMode", "recursive"),
    ]);
    drv.compute_fixed(FixedHash::parse(sri, Some("sha256"), Some("recursive")).unwrap())
        .unwrap()
}

fn select_source(source: &ComputedFixed) -> Input<'static> {
    Input {
        input_hash: source.output.input_hash,
        outputs: BTreeSet::from(["out"]),
    }
}

fn select<'a>(drv: &Computed, outputs: &[&'a str]) -> Input<'a> {
    Input {
        input_hash: drv.input_hash,
        outputs: outputs.iter().copied().collect(),
    }
}

/// A derivation with three outputs. Only its `.drv` path depends on `arg`.
fn middle(arg: &str) -> Computed {
    let source = source(arg);
    let mut drv = plain("mid", &["out", "dev", "doc"]);
    drv.env.extend([
        ("dep", source.output.path.as_str()),
        ("outputs", "out dev doc"),
    ]);
    drv.inputs.insert(&source.drv_path, select_source(&source));
    drv.compute().unwrap()
}

#[test]
fn sources_with_the_same_content_are_one_input() {
    let (first, second) = (source("1"), source("2"));
    assert_eq!(
        first.drv_path,
        "/nix/store/c7gbmv21h5b7xbf6gr3v56sam8p6d0dd-src.drv"
    );
    assert_eq!(
        second.drv_path,
        "/nix/store/qjzcgw7z7wkn77f109nacqyr5i9ln6px-src.drv"
    );
    let path = "/nix/store/brxav88rzrya6bhi20qbzdb13b9f9sj5-src";
    assert_eq!(first.output.path, path);
    assert_eq!(second.output.path, path);

    let deps = format!("{path} {path}");
    let mut user = plain("u", &["out"]);
    user.env.insert("deps", &deps);
    for source in [&first, &second] {
        user.inputs.insert(&source.drv_path, select_source(source));
    }
    assert_eq!(
        user.masked_inputs(),
        r#"[("e1ffaa21a6c5750e36a5a363d25b84296f62972c6e6789d3ca008f15f9c71d8c",["out"])]"#
    );
    let user = user.compute().unwrap();
    assert_eq!(
        user.drv_path,
        "/nix/store/3xy5h7fzckjk4xmixvw1yqdyzihjr2yq-u.drv"
    );
    assert_eq!(
        user.outputs["out"],
        "/nix/store/ksis3gpy3aql4ii0qm9frw80irgsgb2g-u"
    );
}

#[test]
fn merged_inputs_select_the_outputs_of_all_of_them() {
    let (first, second) = (middle("1"), middle("2"));
    assert_ne!(first.drv_path, second.drv_path);
    // Which of the two an output is selected from makes no difference.
    let cases: [(&[&str], &[&str], &str); 7] = [
        (&["out"], &[], "qpb70nrqm97xrcah9irpjiyvkw80pyfv"),
        (&["out"], &["out"], "qpb70nrqm97xrcah9irpjiyvkw80pyfv"),
        (&["dev"], &[], "pvx12xv6ys4l099ql9z5480dsh29gj0l"),
        (&["out", "dev"], &[], "q3aq5yjf03nagqaym0894lmgchmbgcpb"),
        (&["out"], &["dev"], "q3aq5yjf03nagqaym0894lmgchmbgcpb"),
        (&["dev"], &["out"], "q3aq5yjf03nagqaym0894lmgchmbgcpb"),
        (
            &["out", "dev"],
            &["dev", "doc"],
            "bn0fjazyjdychizb6090112bv8wk9w95",
        ),
    ];
    for (from_first, from_second, out) in cases {
        let mut user = plain("u", &["out"]);
        user.env.insert("x", "text");
        for (drv, outputs) in [(&first, from_first), (&second, from_second)] {
            if !outputs.is_empty() {
                user.inputs.insert(&drv.drv_path, select(drv, outputs));
            }
        }
        assert_eq!(
            user.compute().unwrap().outputs["out"],
            format!("/nix/store/{out}-u"),
            "{from_first:?} {from_second:?}"
        );
    }
}

/// The file lists inputs by path, the output path has them by hash.
#[test]
fn merged_inputs_are_sorted_by_hash() {
    let source = source("1");
    let (first, second) = (middle("1"), middle("2"));
    let leaves = ["l1", "l2", "l3"].map(|name| plain(name, &["out"]).compute().unwrap());
    let deps = [
        &leaves[0].outputs["out"],
        &source.output.path,
        &leaves[1].outputs["out"],
        &first.outputs["dev"],
        &leaves[2].outputs["out"],
        &second.outputs["out"],
    ]
    .map(String::as_str)
    .join(" ");
    let mut user = plain("u", &["out"]);
    user.env.insert("deps", &deps);
    user.inputs.extend([
        (first.drv_path.as_str(), select(&first, &["dev"])),
        (&source.drv_path, select_source(&source)),
        (&second.drv_path, select(&second, &["out"])),
    ]);
    for leaf in &leaves {
        user.inputs.insert(&leaf.drv_path, select(leaf, &["out"]));
    }
    assert_eq!(
        user.masked_inputs(),
        concat!(
            r#"[("093c28a7cffed431435a9b84ff8f6e1edf42d753163ce5933fb61f715fa52235",["out"]),"#,
            r#"("4529358ce284768323e348cfed09ed61923ad0e05777e6065c9d08976076cf47",["out"]),"#,
            r#"("460aaa9bd2c19862ba5261b164c62a0745f71e10bd506c365dbe766825db13da",["dev","out"]),"#,
            r#"("6b497657102d80237245a6e426a063905ba2437298b4b1d67ea513489ad998e6",["out"]),"#,
            r#"("e1ffaa21a6c5750e36a5a363d25b84296f62972c6e6789d3ca008f15f9c71d8c",["out"])]"#,
        )
    );
    let user = user.compute().unwrap();
    assert_eq!(
        user.drv_path,
        "/nix/store/ck0rc2ackallximxbafvarnbm22nis9b-u.drv"
    );
    assert_eq!(
        user.outputs["out"],
        "/nix/store/phn2nfvsxp7v8wd0jd21l7fzgmx6a179-u"
    );
}

/// Derivations whose inputs merge to the same text are themselves merged.
#[test]
fn inputs_merge_on_every_level() {
    let (first, second) = (middle("1"), middle("2"));
    let upper = |inputs: &[(&Computed, &[&str])]| {
        let mut drv = plain("mid2", &["out", "dev"]);
        drv.env
            .extend([("deps", OUT_AND_DEV), ("outputs", "out dev")]);
        for (input, outputs) in inputs {
            drv.inputs.insert(&input.drv_path, select(input, outputs));
        }
        drv.compute().unwrap()
    };
    let one = upper(&[(&first, &["out", "dev"])]);
    let both = upper(&[(&first, &["out"]), (&second, &["dev"])]);
    assert_eq!(
        one.drv_path,
        "/nix/store/35nfghrxjsv9v6kcqrhky9vng29nyik2-mid2.drv"
    );
    assert_eq!(
        both.drv_path,
        "/nix/store/2rrqfsq96bsk6qryyjl3fsz5fyvbglwl-mid2.drv"
    );
    assert_eq!(one.input_hash, both.input_hash);

    let deps = "/nix/store/pg6bl9vy04mmq4lhyzryl5ggf4s9cr2h-mid2 \
                /nix/store/d6dx8rmmgfj60br6dmgr9pi3bzrn0z6r-mid2-dev";
    let mut top = plain("mid3", &["out", "bin"]);
    top.env.extend([("deps", deps), ("outputs", "out bin")]);
    top.inputs.insert(&one.drv_path, select(&one, &["out"]));
    top.inputs.insert(&both.drv_path, select(&both, &["dev"]));
    assert_eq!(
        top.masked_inputs(),
        r#"[("2cf91d2b708dfde5ba30551c58aa31edf7f06958526958f3f481e3458d58ec5f",["dev","out"])]"#
    );
    assert_eq!(
        top.compute().unwrap().outputs["out"],
        "/nix/store/pgv33hpfaiwrka266aisqldkkm9d82b1-mid3"
    );
}
