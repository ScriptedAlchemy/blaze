//! Both crates call their first file `src/lib.rs`. A location needs the same owner as `file!()`.

use blaze_expand::seen::SeenRoot;
use blaze_expand::{ExpandCx, HostAsk, HostError, HostWhy, Place, PlaceOf};
use blaze_id::{ContentId, CrateItemKey};
use blaze_scope::crate_env::{BinNames, CrateEnv, EnvFacts};
use blaze_scope::graph::Sysroot;
use blaze_scope::resolve::{CrateInput, Found, SourceTexts, resolve_crates};
use blaze_scope::task::Serial;
use blaze_surface::Edition;
use blaze_unit_graph::{Implicit, Prelude, StdIs};

use super::{Keys, SiteCache, SiteGap, Store, caller_site_at, def_site, item_file};
use crate::front2::body_host::{BodyHost, Sourced};

struct Files<'a> {
    envs: [CrateEnv<'a>; 2],
    refused: bool,
}

impl<'a> SourceTexts<'a> for Files<'a> {
    fn read(&self, krate: usize, path: &str) -> Option<&'a str> {
        match (krate, path) {
            (0, "/a/src/lib.rs") | (1, "/b/src/lib.rs") => Some("#![no_core]\npub fn sample() {}\n"),
            _ => None,
        }
    }

    fn crate_env(&self, krate: usize) -> Option<&CrateEnv<'a>> {
        self.envs.get(krate)
    }

    fn source_env(&self, krate: usize) -> Found<&CrateEnv<'a>, HostError> {
        if self.refused {
            Found::Unknown(HostError { ask: HostAsk::Place, why: HostWhy::Unreadable })
        } else {
            Found::of_table(self.crate_env(krate))
        }
    }
}

#[test]
fn calls_definitions_and_traps_use_the_invocation_crates_file_name() {
    let frame = blaze_mem::Frame::new(blaze_mem::tag::Tag::Infer).expect("site frame");
    let erased = blaze_own::Erased::new(&frame);
    let bump = erased.bump();
    let alloc = blaze_own::testing::heap().alloc();
    let input = |name: &'static str, root, shown_from| CrateInput {
        name, key: CrateItemKey(ContentId::of("location test", name.as_bytes())), root, shown_from,
        edition: Edition::E2021,
        implicit: Implicit { std: StdIs::Rust, prelude: Prelude::Rust(edition::Edition::Edition2021), proc_macro: false, entry: false },
        features: &[], deps: &[], cfg: &[], script: None,
    };
    let inputs = [input("app", "/a/src/lib.rs", "/a/"), input("dep", "/b/src/lib.rs", "/b/")];
    let environment = |name, seen, read_folder| CrateEnv::of(EnvFacts {
        crate_name: name, package: Some((name, "1.2.3")), bin: None, seen, read_folder,
        build_script: false, script: None, test_or_bench: false, bin_exes: BinNames::NONE, meta: None,
    }, bump.alloc()).expect("test environment");
    let files = |refused| Files {
        envs: [environment("app", SeenRoot::Member { dir: "crates/app" }, "/a/"), environment("dep", SeenRoot::Package, "/b/")],
        refused,
    };
    let available = files(false);
    let missing = files(true);
    let sources = Sourced(&available);
    let unavailable = Sourced(&missing);
    let names = resolve_crates(&inputs, Sysroot::default(), &available, &Serial, bump).expect("solve both crates");
    let keys = Keys::new_in(alloc);
    let mut store = Store::new(None, &frame, alloc);
    let mut cache = SiteCache::new_in(alloc);
    for (krate, expected) in ["crates/app/src/lib.rs", "dep-1.2.3/src/lib.rs"].into_iter().enumerate() {
        let (lib, module, _) = names.items(krate)
            .find(|(key, _, _)| names.item_text(*key).and_then(|row| row.name) == Some("sample")).expect("sample");
        let key = keys.item(lib).expect("file the function");
        let host = BodyHost::of(&names, Some(&sources), krate, lib, module, alloc);
        assert_eq!(host.place(PlaceOf::File), Ok(Place::Text(expected)));
        store.sources = None;
        assert_eq!(caller_site_at(&names, &keys, &store, key, 0, None).unwrap().file, "src/lib.rs");
        store.sources = Some(&unavailable);
        assert_eq!(caller_site_at(&names, &keys, &store, key, 0, Some(&mut cache)),
            Err(SiteGap::FileEnvironment { item: key, krate, file: 0 }));
        store.sources = Some(&sources);
        let call = caller_site_at(&names, &keys, &store, key, 0, Some(&mut cache)).unwrap();
        assert_eq!(call.file, expected);
        assert_eq!(def_site(&names, &keys, &store, key, Some(&mut cache)).unwrap().file, expected);
        assert_eq!(item_file(&names, &keys, &store, key, Some(&mut cache)), Some(expected));
        assert_eq!(caller_site_at(&names, &keys, &store, key, 0, None).unwrap(), call);
    }
}
