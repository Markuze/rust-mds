//! Load a dump of a metadata pool as a starting MDS would, and print the
//! namespace. Input lines: `D <object> <key> <value>`, `B <object> <data>` and
//! `O <object>` for an object that exists, hex encoded.

use cephfs::InodeStore;
use cephfs::inode::NOSNAP;
use cephfs::load::{Error, Link, Namespace, Source, blob_is_exact, load, load_tables};
use cephfs::snap::{Inodes, SnapRealm, list_at, version_at};
use denc::{Bytes, decode_exact};
use std::collections::BTreeMap;

type Omap = Vec<(Vec<u8>, Bytes)>;

#[derive(Default)]
struct Dump(BTreeMap<String, (Bytes, Omap)>, BTreeMap<String, Bytes>);

impl Source for Dump {
    fn data(&self, object: &str) -> Result<Option<Bytes>, Error> {
        Ok(self.0.get(object).map(|o| o.0.clone()))
    }
    fn omap_header(&self, object: &str) -> Result<Option<Bytes>, Error> {
        Ok(self.1.get(object).cloned())
    }
    fn omap(&self, object: &str) -> Result<Option<Omap>, Error> {
        Ok(self.0.get(object).map(|o| o.1.clone()))
    }
}

fn main() {
    let text = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let mut dump = Dump::default();
    for l in text.lines() {
        let f: Vec<&str> = l.split(' ').collect();
        let hex = |s: &str| Bytes::from(hex::decode(s).unwrap());
        if f[0] == "H" {
            dump.1.insert(f[1].into(), hex(f[2]));
            continue;
        }
        let o = dump.0.entry(f[1].into()).or_default();
        match f[0] {
            "D" => o.1.push((hex(f[2]).to_vec(), hex(f[3]))),
            "B" => o.0 = hex(f.get(2).unwrap_or(&"")),
            _ => {}
        }
    }
    let (ns, journal, overlay) = match load(&dump) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("LOAD FAILED: {e}");
            std::process::exit(1);
        }
    };
    let h = &journal.header;
    eprintln!(
        "journal expire {:#x} header write {:#x} end {:#x} torn {} events {}",
        h.expire_pos,
        h.write_pos,
        journal.end,
        journal.torn,
        journal.events.len()
    );
    eprintln!("events {:?}", overlay.events);
    let exact: Vec<bool> = journal
        .events
        .iter()
        .zip(&journal.raw)
        .filter_map(|((_, e), raw)| blob_is_exact(e, raw))
        .collect();
    eprintln!(
        "metablobs {} byte-identical {}; dentries from journal {} from objects {}; fragments {}",
        exact.len(),
        exact.iter().filter(|x| **x).count(),
        ns.overlay_dentries,
        ns.object_dentries,
        ns.fragments
    );
    match load_tables(&dump, 0, &journal) {
        Ok(t) => {
            println!(
                "TABLE sessionv {} inov {}",
                t.session_version, t.ino_version
            );
            println!("TABLE free {:x?}", t.free.0);
            for s in t.sessions.values() {
                println!(
                    "TABLE client {} addr {} auth {} {} requests {:?} flushes {:?} prealloc {:x?} features {}",
                    s.inst.0.1,
                    s.inst.1,
                    s.auth_name.0,
                    String::from_utf8_lossy(&s.auth_name.1),
                    s.completed_requests,
                    s.completed_flushes,
                    s.prealloc_inos.0,
                    hex::encode(&s.metadata.features)
                );
            }
        }
        Err(e) => println!("TABLE FAILED {e}"),
    }
    let inodes = Inodes::new(&ns);
    // The head, then every snapshot of every directory that has some.
    print_tree(&ns, &inodes, 1, String::new(), NOSNAP);
    for s in inodes_with_realm(&ns) {
        let r: SnapRealm = decode_exact(s.snap_blob.clone().into(), "sr_t").unwrap();
        for (id, info) in &r.snaps {
            let name = String::from_utf8_lossy(&info.name).into_owned();
            let prefix = format!("SNAP:{}:{name}", s.inode.ino);
            print_tree(&ns, &inodes, s.inode.ino, prefix, *id);
        }
    }
    for stray in 0x600..0x60a_u64 {
        for (name, s) in list_at(&ns, &inodes, stray, NOSNAP) {
            let s = s.unwrap();
            eprintln!(
                "stray {} ino {} nlink {} size {}",
                String::from_utf8_lossy(name),
                s.inode.ino,
                s.inode.nlink,
                s.inode.size
            );
        }
    }
}

fn inodes_with_realm(ns: &Namespace) -> Vec<&InodeStore> {
    let entries = ns
        .dirs
        .values()
        .flatten()
        .filter_map(|((_, last), e)| match &e.link {
            Link::Primary(s) if *last == NOSNAP => Some(&**s),
            _ => None,
        });
    ns.roots
        .values()
        .chain(entries)
        .filter(|s| !s.snap_blob.is_empty())
        .collect()
}

fn print_tree(ns: &Namespace, inodes: &Inodes, top: u64, prefix: String, snap: u64) {
    let mut todo = vec![(top, prefix)];
    while let Some((dir, path)) = todo.pop() {
        for (name, s) in list_at(ns, inodes, dir, snap) {
            let p = format!("{path}/{}", String::from_utf8_lossy(name));
            let Some(s) = s else {
                println!("{p}|DANGLING");
                continue;
            };
            let (i, xattrs) = version_at(s, snap);
            if i.is_dir() {
                todo.push((i.ino, p.clone()));
            }
            let x: Vec<String> = xattrs
                .iter()
                .map(|(k, v)| format!("{}={}", String::from_utf8_lossy(k), hex::encode(v)))
                .collect();
            println!(
                "{p}|{}|{:o}|{}|{}|{}|{}|{}.{:09}|{}|{}",
                i.ino,
                i.mode,
                i.uid,
                i.gid,
                if i.is_dir() { 0 } else { i.size },
                if i.is_dir() { 0 } else { i.nlink },
                i.mtime.sec,
                i.mtime.nsec,
                String::from_utf8_lossy(&s.symlink),
                x.join(",")
            );
        }
    }
}
