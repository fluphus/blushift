use super::*;
use crate::deps::test_support::TempDir;
use atlas_udf::test_image::{Entry, Opts, build};

fn xml(name: &str, fields: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<disclib xmlns="urn:BDA:bdmv;disclib" xmlns:d="urn:BDA:bdmv;discinfo"
    xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
    xsi:schemaLocation="urn:BDA:bdmv;disclib disclib.xsd">
  <d:discinfo>
    <d:title><d:name>{name}</d:name><d:alternative>Other</d:alternative>{fields}</d:title>
    <d:description><d:thumbnail href="../../private.png"/></d:description>
    <d:tableOfContents><d:titleName titleNumber="9">Chapter</d:titleName></d:tableOfContents>
  </d:discinfo>
</disclib>"#
    )
}

fn parse(text: &str) -> Option<DiscLabel> {
    parse_xml("jpn".into(), text.as_bytes())
}

// 只替换盘类型/挂载表检查，所有文件均在临时目录内，不查询任何真实驱动器。
fn local(kind: &str, path: &Path) -> Vec<DiscLabel> {
    Source::parse(&format!("{kind}:{}", path.display()), None)
        .and_then(|source| source.read(|_| None, |p, optical| p == path && !optical))
        .unwrap_or_default()
}

#[test]
fn title_is_unicode_text_in_the_disc_namespace_and_roundtrips() {
    let label = parse(&format!(
        "\u{feff}{}",
        xml(
            "  映画 &amp; &#x661F;<!--comment-->の<![CDATA[<旅>]]> 🌌 &quot;Ω&quot;  ",
            "<d:numSets> 4 </d:numSets><d:setNumber>02</d:setNumber>"
        )
    ))
    .unwrap();
    assert_eq!(label.language, "jpn");
    assert_eq!(label.name, "映画 & 星の<旅> 🌌 \"Ω\"");
    assert_eq!((label.number, label.total), (Some(2), Some(4)));
    let value = serde_json::to_value(&label).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "language":"jpn", "name":label.name, "number":2, "total":4
        })
    );
    assert_eq!(serde_json::from_value::<DiscLabel>(value).unwrap(), label);
}

#[test]
fn bom_utf16_is_strict_and_utf8_decoding_is_not_lossy() {
    let data = xml("海辺 蜃気楼 🌊", "").replace("UTF-8", "UTF-16");
    for little in [true, false] {
        let mut bytes = Vec::new();
        for unit in "\u{feff}".encode_utf16().chain(data.encode_utf16()) {
            bytes.extend(if little {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        assert_eq!(
            parse_xml("jpn".into(), &bytes).unwrap().name,
            "海辺 蜃気楼 🌊"
        );
        bytes.pop();
        assert!(parse_xml("jpn".into(), &bytes).is_none());
    }
    let mut bytes = xml("bad", "").into_bytes();
    bytes.push(0xff);
    assert!(parse_xml("eng".into(), &bytes).is_none());
}

#[test]
fn only_explicit_positive_and_consistent_set_fields_are_evidence() {
    for (extra, expected) in [
        ("", (None, None)),
        ("<d:setNumber>2</d:setNumber>", (Some(2), None)),
        ("<d:numSets>8</d:numSets>", (None, Some(8))),
        (
            "<d:discNumber>2</d:discNumber><d:total>3</d:total>",
            (None, None),
        ),
        (
            "<d:setNumber>0</d:setNumber><d:numSets>-3</d:numSets>",
            (None, None),
        ),
        (
            "<d:setNumber>4</d:setNumber><d:numSets>3</d:numSets>",
            (None, None),
        ),
        (
            "<d:setNumber>1</d:setNumber><d:setNumber>2</d:setNumber>",
            (None, None),
        ),
        (
            "<d:setNumber>+3</d:setNumber><d:numSets>4294967296</d:numSets>",
            (None, None),
        ),
    ] {
        let label = parse(&xml("Disc 7 of 20", extra)).unwrap();
        assert_eq!((label.number, label.total), expected, "{extra}");
    }
}

#[test]
fn reject_dtd_spoofed_structure_bad_text_and_ambiguous_names() {
    let good = xml("pure", "");
    let untrusted = [
        good.replace("urn:BDA:bdmv;discinfo", "urn:example:foreign"),
        good.replace("urn:BDA:bdmv;disclib", "urn:example:foreign"),
        good.replace("d:title>", "d:description>"),
        good.replace("</disclib>", ""),
        good.replace("pure", "<d:other>Title</d:other>"),
        good.replace("pure", "A</d:name><d:name>B"),
        good.replace("pure", "&unknown;"),
        good.replace("pure", " "),
        good.replace("pure", "\u{202e}bad"),
        good.replace("pure", "&#0;"),
        good.replace("pure", &"字".repeat(MAX_NAME_CHARS + 1)),
        good.replace("pure", &"<x/>".repeat(5000)),
        good.replace(
            "<disclib ",
            "<!DOCTYPE disclib [<!ENTITY x SYSTEM 'file:///secret'>]><disclib ",
        )
        .replace("pure", "&x;"),
        good.replace(
            "<disclib ",
            "<!DOCTYPE disclib [<!ENTITY x 'inside'>]><disclib ",
        )
        .replace("pure", "&x;"),
        "<root><discinfo><title><name>wrong</name></title></discinfo></root>".into(),
        "<discinfo><title><alternative>Not the title</alternative></title></discinfo>".into(),
    ];
    for (i, bad) in untrusted.iter().enumerate() {
        assert!(parse(bad).is_none(), "case {i}");
    }
    for path in [
        r"C:\Users\person\movie",
        r"\\host\share\name",
        "/home/alice/movies",
        "file:///secret",
        "Movie (/home/alice/private.iso)",
        "Movie [~/private]",
        "../private",
        "https://invalid.example/movie",
    ] {
        assert!(parse(&xml(path, "")).is_none(), "{path}");
    }
    assert_eq!(
        parse(&xml("Fate/stay night / 特典", "")).unwrap().name,
        "Fate/stay night / 特典"
    );
}

#[test]
fn file_source_is_scoped_sorted_and_ignores_invalid_siblings() {
    let root = TempDir::new("bdmt-多言語");
    for (name, title) in [
        ("BDMT_JPN.XML", "空の彼方"),
        ("bdmt_chi.xml", "繁體中文"),
        ("bdmt_zho.xml", "简体中文"),
        ("bdmt_Eng.xml", "Sky &amp; Sea"),
        ("bdmt_en.xml", "two"),
        ("bdmt_3d0.xml", "digits"),
        ("bdmt_zzz.xml", "not a language"),
        ("bdmt_eng.xml.bak", "backup"),
        ("bdmt_éx.xml", "nonascii"),
        ("other.xml", "other"),
        ("archive/bdmt_fra.xml", "nested"),
    ] {
        root.write(&format!("BDMV/META/DL/{name}"), xml(title, "").as_bytes());
    }
    root.write("BDMV/META/DL/bdmt_ita.xml", b"bad xml");
    root.write(
        "BDMV/META/DL/bdmt_nld.xml",
        xml("oversized", &" ".repeat(MAX_XML)).as_bytes(),
    );
    root.write("META/DL/bdmt_rus.xml", xml("outside", "").as_bytes());
    root.mkdir("BDMV/META/DL/bdmt_kor.xml");
    let from_root = local("file", root.path());
    assert_eq!(from_root, local("FILE", &root.path().join("BDMV")));
    let pairs = from_root
        .iter()
        .map(|l| (l.language.as_str(), l.name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        pairs,
        [
            ("chi", "繁體中文"),
            ("eng", "Sky & Sea"),
            ("jpn", "空の彼方"),
            ("zho", "简体中文")
        ]
    );
    for invalid in [
        "BDMV/META/DL",
        "BDMV/META",
        "META",
        "BDMV/META/DL/bdmt_chi.xml",
        "missing",
    ] {
        assert!(
            local("file", &root.path().join(invalid)).is_empty(),
            "{invalid}"
        );
    }
    let source = format!("file:{}", root.path().display());
    assert_eq!(
        Source::parse(&source, None)
            .unwrap()
            .read(|_| None, |_, _| false),
        None
    );
    assert!(local("file", &root.path().join("META/../BDMV")).is_empty());
}

#[test]
fn lowercase_backup_paths_and_unprefixed_xml_use_the_same_strict_structure() {
    let root = TempDir::new("bdmt-lowercase");
    root.write(
        "bdmv/meta/dl/bdmt_eng.xml",
        b"<disclib><discinfo><title><name>A &amp; B</name><setNumber>1</setNumber></title></discinfo></disclib>",
    );
    let expected = [DiscLabel {
        language: "eng".into(),
        name: "A & B".into(),
        number: Some(1),
        total: None,
    }];
    assert_eq!(local("file", root.path()), expected);
    assert_eq!(local("file", &root.path().join("bdmv")), expected);
}

#[test]
fn udf_250_only_reads_regular_disc_labels() {
    let root = TempDir::new("bdmt-iso");
    let valid = xml("夜空 &amp; 海", "<d:setNumber>1</d:setNumber>");
    let tree = [
        Entry::dir(
            "bdmv",
            vec![Entry::dir(
                "Meta",
                vec![Entry::dir(
                    "dl",
                    vec![
                        Entry::file("bDmt_jpN.xml", valid.as_bytes()),
                        Entry::link("bdmt_eng.xml", "/private.xml"),
                        Entry::file(
                            "bdmt_kor.xml",
                            xml("too big", &" ".repeat(MAX_XML)).as_bytes(),
                        ),
                        Entry::file("bdmt_fra.xml", b"<malformed/>"),
                        Entry::file("bdmt_it.xml", valid.as_bytes()),
                        Entry::dir("bdmt_ger.xml", vec![]),
                    ],
                )],
            )],
        ),
        Entry::file("private.xml", xml("private", "").as_bytes()),
    ];
    let opts = Opts {
        metadata: true,
        extended: true,
        ..Default::default()
    };
    let iso = root.write("disc.ISO", &build(&tree, &opts));
    let found = local("iso", &iso);
    assert_eq!(
        local("iso", &root.write("backup", &build(&tree, &opts))),
        found
    );
    assert_eq!(
        found,
        [DiscLabel {
            language: "jpn".into(),
            name: "夜空 & 海".into(),
            number: Some(1),
            total: None
        }]
    );
    assert!(local("file", &iso).is_empty());
    assert!(local("iso", &root.write("bad.iso", b"not a disc")).is_empty());
    let links = [
        Entry::dir("BDMV", vec![Entry::link("META", "/outside")]),
        Entry::dir(
            "outside",
            vec![Entry::dir(
                "DL",
                vec![Entry::file("bdmt_jpn.xml", valid.as_bytes())],
            )],
        ),
    ];
    assert!(local("iso", &root.write("links.iso", &build(&links, &opts))).is_empty());
}

#[test]
fn udf_reads_are_bounded_even_for_small_or_out_of_range_requests() {
    use atlas_fs_core::io::block::BlockSource;
    let root = TempDir::new("bdmt-bytes");
    let path = root.write("sample.iso", b"abcdef");
    let image = Image {
        size: 6,
        reader: Mutex::new((File::open(path).unwrap(), 2048)),
    };
    let mut buf = [0; 3];
    assert!(image.read_at(4, &mut buf).is_err());
    assert!(image.read_at(u64::MAX, &mut buf).is_err());
    image.read_at(2, &mut buf).unwrap();
    assert_eq!(&buf, b"cde");
    assert!(image.read_at(0, &mut buf).is_err());
    image.read_at(6, &mut []).unwrap();
}

#[test]
fn language_filenames_preserve_iso_639_2_variants_and_reject_unknown_codes() {
    for lang in [
        "chi", "zho", "jpn", "kor", "fre", "fra", "ger", "deu", "und", "eng", "spa",
    ] {
        assert_eq!(language(&format!("BDMT_{lang}.Xml")).as_deref(), Some(lang));
    }
    for invalid in [
        "bdmt_qaa.xml",
        "bdmt_xyz.xml",
        "bdmt_XXX.xml",
        "bdmt_en.xml",
        "../bdmt_eng.xml",
        "bdmt_zho.xml:stream",
    ] {
        assert!(language(invalid).is_none(), "{invalid}");
    }
    let codes = ISO_639_2.split_ascii_whitespace().collect::<Vec<_>>();
    assert!(codes.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(
        codes
            .iter()
            .all(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_lowercase()))
    );
}

#[test]
fn file_and_entry_read_budgets_are_independent() {
    use std::cell::Cell;
    let count = Cell::new(0);
    let entries = ISO_639_2
        .split_ascii_whitespace()
        .map(|lang| (format!("bdmt_{lang}.xml"), ()));
    let reads = |()| {
        count.set(count.get() + 1);
        None
    };
    assert!(
        collect_labels(entries.clone().take(MAX_ENTRIES), reads)
            .unwrap()
            .is_empty()
    );
    assert_eq!(count.get(), MAX_LABELS);
    assert!(collect_labels(entries.take(MAX_ENTRIES + 1), reads).is_none());
    assert_eq!(count.get(), MAX_LABELS);
    assert!(
        collect_labels(
            [("bdmt_eng.xml".into(), ()), ("BDMT_ENG.XML".into(), ())].into_iter(),
            reads
        )
        .unwrap()
        .is_empty()
    );
    assert_eq!(count.get(), MAX_LABELS);
}

#[test]
fn sources_do_not_guess_drives_or_follow_spoofed_devices() {
    for source in [
        "",
        "disc:",
        "disc:9999",
        "disc:-1",
        "disc:1/2",
        "disc:+0",
        "dev:",
        "dev:/dev/sr0/../../etc",
        r"dev:\\.\PhysicalDrive0",
        r"file:\\host\share",
        r"file:\\?\D:\films",
        "file:../disc",
        "iso:movie.iso",
        "file://remote/files",
        "file:/bad\0directory",
        "iso:https://invalid/movie.iso",
        "unknown:test",
    ] {
        assert!(Source::parse(source, Some('D')).is_none(), "{source:?}");
    }
    assert!(read_titles("disc:0", None).is_empty());
    assert!(read_titles("dev:F:", None).is_empty());
    assert_eq!(
        Source::parse("DISC:0", Some('F')),
        Some(Source::Volume('F'))
    );
    #[cfg(windows)]
    {
        assert_eq!(
            Source::parse("dev:f:", Some('F')),
            Some(Source::Volume('F'))
        );
        assert!(Source::parse("dev:H:", Some('F')).is_none());
        for source in [
            r"iso:C:\NUL.iso",
            r"file:C:\COM1\BDMV",
            r"iso:C:\film.iso:fake.iso",
            r"file:C:\a\..\BDMV",
            r"file:C:\a.\BDMV",
        ] {
            assert!(Source::parse(source, None).is_none(), "{source}");
        }
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            Source::parse("dev:/dev/sr10", Some('a')),
            Some(Source::Volume('a'))
        );
        assert_eq!(
            Source::parse("dev:sr0", Some('0')),
            Some(Source::Volume('0'))
        );
        assert!(Source::parse("dev:sr10", Some('A')).is_none());
        assert!(Source::parse("dev:sr10", Some('0')).is_none());
    }
}

#[cfg(any(unix, windows))]
#[test]
fn links_in_the_file_directory_and_image_path_are_rejected() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let root = TempDir::new("bdmt-links");
    let data = xml("private", "");
    let outside = root.write("outside/BDMV/META/DL/bdmt_eng.xml", data.as_bytes());
    let dl = root.mkdir("disc/BDMV/META/DL");
    let result = symlink_file(&outside, dl.join("bdmt_eng.xml"));
    #[cfg(windows)]
    if matches!(&result, Err(err) if err.raw_os_error() == Some(1314)) {
        return; // Windows 普通用户可能无创建符号链接权限。
    }
    result.unwrap();
    assert!(local("file", &root.path().join("disc")).is_empty());
    let link = root.path().join("redirect");
    symlink_dir(root.path().join("outside"), &link).unwrap();
    assert!(local("file", &link).is_empty());
    assert!(local("file", &link.join("")).is_empty());
    assert!(local("file", &link.join(".")).is_empty());
    assert!(local("file", &link.join("BDMV")).is_empty());
    let disc = root.mkdir("other/BDMV");
    symlink_dir(root.path().join("outside/BDMV/META"), disc.join("META")).unwrap();
    assert!(local("file", &disc).is_empty());
    let target = root.write("outside.iso", b"not an iso");
    let link = root.path().join("link.iso");
    symlink_file(target, &link).unwrap();
    assert!(open_plain(&link, false).is_err());
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn checked_parent_cannot_be_substituted_before_a_read() {
    let root = TempDir::new("bdmt-pin");
    let old = root.mkdir("old");
    let moved = root.path().join("moved");
    let dir = Directory::open(&old).unwrap();
    #[cfg(windows)]
    {
        assert!(fs::rename(&old, &moved).is_err());
        drop(dir);
        fs::rename(&old, &moved).unwrap();
    }
    #[cfg(target_os = "linux")]
    {
        fs::rename(&old, &moved).unwrap();
        root.write("old/forged.xml", b"wrong");
        assert!(open_plain(&dir.path.join("forged.xml"), false).is_err());
    }
}

#[cfg(windows)]
#[test]
fn local_paths_and_physical_drives_have_separate_drive_types() {
    use crate::disc::drives::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_REMOTE};
    assert!(eligible_drive(DRIVE_CDROM, true));
    assert!(!eligible_drive(DRIVE_CDROM, false));
    assert!(eligible_drive(DRIVE_FIXED, false));
    assert!(!eligible_drive(DRIVE_FIXED, true));
    for optical in [false, true] {
        assert!(!eligible_drive(DRIVE_REMOTE, optical));
        assert!(!eligible_drive(0, optical));
    }
}

#[test]
fn only_a_mapped_already_mounted_volume_can_supply_disc_metadata() {
    let root = TempDir::new("bdmt-volume");
    let volume = root.mkdir("BDMV");
    root.write(
        "BDMV/BDMV/META/DL/bdmt_eng.xml",
        xml("Volume", "").as_bytes(),
    );
    root.write("BDMV/META/DL/bdmt_eng.xml", xml("Outside", "").as_bytes());
    let source = || Source::parse("disc:8", Some('1')).unwrap();
    assert!(source().read(|_| None, |_, _| panic!("no mount")).is_none());
    let labels = source()
        .read(
            |slot| (slot == '1').then_some(volume.clone()),
            |path, optical| optical && path == volume,
        )
        .unwrap();
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].name, "Volume");
}

#[test]
fn mounts_are_checked_before_access_without_opening_devices() {
    let mounts = "/dev/sda / ext4 rw 0 0\n/dev/sr1 /media/Disc\\0402 udf ro 0 0\nserver:/video /nas nfs rw 0 0\nnone /auto autofs rw 0 0\n//host/path /other/BDMV/META cifs rw 0 0\n";
    assert!(local_mounts(mounts, Path::new("/media/Disc 2"), true));
    assert_eq!(
        linux_mounted_root(mounts, '1'),
        Some(PathBuf::from("/media/Disc 2"))
    );
    assert_eq!(linux_mounted_root(mounts, '2'), None);
    assert_eq!(linux_mounted_root(mounts, 'A'), None);
    let stacked = format!("{mounts}/dev/sda /media/Disc\\0402 ext4 rw 0 0\n");
    assert!(!local_mounts(&stacked, Path::new("/media/Disc 2"), true));
    assert!(!local_mounts(
        mounts,
        Path::new("/media/Disc 2/BDMV"),
        false
    ));
    assert!(local_mounts(mounts, Path::new("/home/local.iso"), false));
    assert!(!local_mounts(mounts, Path::new("/mnt/ordinary"), true));
    for path in [
        "/proc/self/fd/4",
        "/dev/sr1",
        "/sys/block",
        "/nas/file.iso",
        "/auto/movie",
        "/other",
    ] {
        assert!(!local_mounts(mounts, Path::new(path), false), "{path}");
    }
}
