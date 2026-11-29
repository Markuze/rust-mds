//! Decode a dump of a CephFS metadata pool, re-encode it and print the
//! namespace for comparison with a C++ MDS mount.
//!
//! Input lines: `D <object> <hex key> <hex value>`, `H <object> <hex header>`,
//! `I <object> <hex data>`.

use cephfs::{Dentry, DentryValue, Fnode, InodeStore, decode_inode_object, parse_key};
use denc::{Bytes, Encode, decode_exact, encode_to_bytes};
use std::collections::BTreeMap;

fn line(path: &str, s: &InodeStore) -> String {
    let i = &s.inode;
    let x: Vec<String> = s
        .xattrs
        .iter()
        .map(|(k, v)| format!("{}={}", String::from_utf8_lossy(k), hex::encode(v)))
        .collect();
    format!(
        "{path}|{}|{:o}|{}|{}|{}|{}|{}.{:09}|{}|{}|{}",
        i.ino,
        i.mode,
        i.uid,
        i.gid,
        if i.is_dir() { 0 } else { i.size },
        if i.is_dir() { 0 } else { i.nlink },
        i.mtime.sec,
        i.mtime.nsec,
        i.rdev,
        String::from_utf8_lossy(&s.symlink),
        x.join(",")
    )
}

fn main() {
    let text = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let (mut n, mut exact, mut fnodes, mut fexact, mut snaps) = (0, 0, 0, 0, 0);
    let mut dirs: BTreeMap<u64, Vec<(String, Dentry)>> = BTreeMap::new();
    let mut inodes = BTreeMap::new();
    let mut bad = 0;
    for l in text.lines() {
        let f: Vec<&str> = l.split(' ').collect();
        let raw = Bytes::from(hex::decode(f[f.len() - 1]).unwrap());
        let ino = u64::from_str_radix(f[1].split('.').next().unwrap(), 16).unwrap();
        match f[0] {
            "D" => {
                n += 1;
                let key = hex::decode(f[2]).unwrap();
                let (name, snap) = parse_key(&key).unwrap();
                assert_eq!(cephfs::dentry::make_key(name, snap), key);
                match decode_exact::<Dentry>(raw.clone(), "dentry") {
                    Ok(d) => {
                        exact += usize::from(encode_to_bytes(&d, 0) == raw);
                        if snap == cephfs::inode::NOSNAP {
                            let name = String::from_utf8(name.to_vec()).unwrap();
                            if let DentryValue::Primary(s) = &d.value {
                                inodes.insert(s.inode.ino, (**s).clone());
                            }
                            dirs.entry(ino).or_default().push((name, d));
                        } else {
                            snaps += 1;
                        }
                    }
                    Err(e) => {
                        bad += 1;
                        eprintln!("BAD {} {}: {e}", f[1], String::from_utf8_lossy(&key));
                    }
                }
            }
            "H" => {
                fnodes += 1;
                let h: Fnode = decode_exact(raw.clone(), "fnode").unwrap();
                fexact += usize::from(encode_to_bytes(&h, 0) == raw);
            }
            "I" => {
                let s = decode_inode_object(raw.clone()).unwrap();
                let mut b = denc::BytesMut::new();
                b.extend_from_slice(&raw[..4 + 19]);
                s.encode(&mut b, 0);
                eprintln!("inode object {} byte-identical {}", f[1], b == raw);
                inodes.insert(s.inode.ino, s);
            }
            other => panic!("{other}"),
        }
    }
    eprintln!(
        "dentries {n} byte-identical {exact} undecodable {bad} snapshot {snaps}; fnodes {fnodes} byte-identical {fexact}"
    );
    let mut todo = vec![(1u64, String::new())];
    while let Some((dir, path)) = todo.pop() {
        for (name, d) in dirs.get(&dir).map(Vec::as_slice).unwrap_or(&[]) {
            let p = format!("{path}/{name}");
            let s = match &d.value {
                DentryValue::Primary(s) => {
                    if s.inode.is_dir() {
                        todo.push((s.inode.ino, p.clone()));
                    }
                    s
                }
                DentryValue::Remote { ino, .. } => &inodes[ino],
            };
            println!("{}", line(&p, s));
        }
    }
}
