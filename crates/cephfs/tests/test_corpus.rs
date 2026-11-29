//! Every sample of these types in Ceph's object corpus (0.52 to 20.3) must
//! decode, consume its input, and re-encode to a value `ceph-dencoder` reads
//! as it reads the original. Skips when the corpus or the tool is absent:
//! set `CEPH_OBJECT_CORPUS` and `CEPH_DENCODER`.

use cephfs::journal::{DirLump, FullBit, Header, MetaBlob, NullBit, RemoteBit};
use cephfs::snap::{SnapInfo, SnapRealm};
use cephfs::tables::Session;
use cephfs::{Fnode, Inode, InodeStore};
use denc::{BytesMut, Decode, Encode};
use std::path::{Path, PathBuf};
use std::process::Command;

fn dump(tool: &Path, ty: &str, file: &Path) -> Option<String> {
    let o = Command::new(tool)
        .args(["type", ty, "import"])
        .arg(file)
        .args(["decode", "dump_json"])
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn check<T: Decode + Encode>(dirs: &[&str], ty: &str) {
    let (Some(corpus), Some(tool)) = (
        std::env::var_os("CEPH_OBJECT_CORPUS").map(PathBuf::from),
        std::env::var_os("CEPH_DENCODER").map(PathBuf::from),
    ) else {
        eprintln!("CEPH_OBJECT_CORPUS or CEPH_DENCODER unset; skipping");
        return;
    };
    let mut releases: Vec<_> = std::fs::read_dir(corpus.join("archive"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    releases.sort();
    let (mut seen, mut compared, mut both_refuse, mut failures) = (0, 0, 0, Vec::new());
    for release in releases {
        for dir in dirs {
            let Ok(files) = std::fs::read_dir(release.join("objects").join(dir)) else {
                continue;
            };
            for file in files {
                let file = file.unwrap().path();
                let mut raw = denc::Bytes::from(std::fs::read(&file).unwrap());
                seen += 1;
                // Parity: accept exactly what the reference accepts.
                let want = dump(&tool, ty, &file);
                let value = match (T::decode(&mut raw), &want) {
                    (Ok(v), Some(_)) if raw.is_empty() => v,
                    (Ok(_), Some(_)) => {
                        failures.push(format!("{}: {} bytes left", file.display(), raw.len()));
                        continue;
                    }
                    (Err(e), Some(_)) => {
                        failures.push(format!("{}: {e}", file.display()));
                        continue;
                    }
                    (Ok(_), None) => {
                        failures.push(format!("{}: only we accept it", file.display()));
                        continue;
                    }
                    (Err(_), None) => {
                        both_refuse += 1;
                        continue;
                    }
                };
                let mut b = BytesMut::new();
                value.encode(&mut b, 0);
                let out = std::env::temp_dir().join(format!(
                    "cephfs-corpus-{}-{}",
                    std::process::id(),
                    ty.replace(['<', '>', ':'], "_")
                ));
                std::fs::write(&out, &b).unwrap();
                let got = dump(&tool, ty, &out);
                std::fs::remove_file(&out).unwrap();
                compared += 1;
                if got != want {
                    failures.push(format!(
                        "{}: reference reads our encoding differently (readable: {})",
                        file.display(),
                        got.is_some()
                    ));
                }
            }
        }
    }
    eprintln!(
        "CORPUS {ty}: {seen} samples, {compared} compared, {both_refuse} refused by both, {} failures",
        failures.len()
    );
    assert!(compared > 0, "no sample of {ty} was compared");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn inode() {
    check::<Inode>(
        &["inode_t", "inode_t<std::allocator>"],
        "inode_t<std::allocator>",
    );
}

#[test]
fn inode_store() {
    check::<InodeStore>(&["InodeStore"], "InodeStore");
}

#[test]
fn fnode() {
    check::<Fnode>(&["fnode_t"], "fnode_t");
}

#[test]
fn meta_blob() {
    check::<MetaBlob>(&["EMetaBlob"], "EMetaBlob");
}

#[test]
fn full_bit() {
    check::<FullBit>(&["EMetaBlob::fullbit"], "EMetaBlob::fullbit");
}

#[test]
fn remote_bit() {
    check::<RemoteBit>(&["EMetaBlob::remotebit"], "EMetaBlob::remotebit");
}

#[test]
fn null_bit() {
    check::<NullBit>(&["EMetaBlob::nullbit"], "EMetaBlob::nullbit");
}

#[test]
fn dir_lump() {
    check::<DirLump>(&["EMetaBlob::dirlump"], "EMetaBlob::dirlump");
}

#[test]
fn journal_header() {
    check::<Header>(&["Journaler::Header"], "Journaler::Header");
}

#[test]
fn snap_info() {
    check::<SnapInfo>(&["SnapInfo"], "SnapInfo");
}

#[test]
fn snap_realm() {
    check::<SnapRealm>(&["sr_t"], "sr_t");
}

#[test]
fn session() {
    check::<Session>(&["session_info_t"], "session_info_t");
}
