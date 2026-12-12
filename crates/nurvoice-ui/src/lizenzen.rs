//! The settings page "lizenzen" (ui/lizenzen.slint): NurVoice's own license,
//! every model of the catalog with license and attribution, the bundled
//! fonts, and the Rust libraries compiled into the programs grouped by
//! license. The library list is generated together with
//! THIRD-PARTY-LICENSES.md by scripts/licenses.sh; that file holds the full
//! texts and is shipped next to the programs.

use std::path::{Path, PathBuf};

use nurvoice_base::i18n::{tr, trf};
use nurvoice_models as nm;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{AppWindow, LizenzZeile, Lizenzen};

/// `LICENSE<TAB>crate crate …`, one line per license, written by scripts/licenses.sh.
const BIBLIOTHEKEN: &str = include_str!("../lizenzen/bibliotheken.tsv");

pub const DATEI: &str = "THIRD-PARTY-LICENSES.md";

/// The model's line: who made it, the original, and the repository the
/// files come from when that is a converted copy.
pub fn modell_text(m: &nm::Model) -> String {
    let kopie = format!("huggingface.co/{}", m.repo);
    match (m.author.is_empty(), m.origin.is_empty() || m.origin == kopie) {
        (true, _) => trf("from {repo}.", &[("repo", &kopie)]),
        (false, true) => trf("by {author}, from {repo}.", &[("author", &m.author), ("repo", &kopie)]),
        (false, false) => trf(
            "by {author}. original: {origin}. downloaded from {repo}, a converted copy.",
            &[("author", &m.author), ("origin", &m.origin), ("repo", &kopie)],
        ),
    }
}

pub fn modelle(catalog: &nm::Catalog) -> Vec<LizenzZeile> {
    catalog
        .models
        .iter()
        .map(|m| LizenzZeile {
            name: crate::modelle::katalog_text(&m.label).into(),
            lizenz: if m.license.is_empty() { "?".into() } else { m.license.clone().into() },
            text: modell_text(m).into(),
        })
        .collect()
}

fn schriften() -> Vec<LizenzZeile> {
    [
        ("Archivo", "© 2020 The Archivo Project Authors, github.com/Omnibus-Type/Archivo"),
        ("Doto", "© 2024 The Doto Project Authors, github.com/oliverlalan/Doto"),
    ]
    .into_iter()
    .map(|(name, text)| LizenzZeile { name: name.into(), lizenz: "OFL-1.1".into(), text: text.into() })
    .collect()
}

/// The library groups, largest first: "212 libraries" and their names.
pub fn bibliotheken(tsv: &str) -> Vec<LizenzZeile> {
    let mut v: Vec<(String, Vec<&str>)> = tsv
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(lizenz, namen)| (lizenz.to_string(), namen.split_whitespace().collect()))
        .filter(|(_, n): &(String, Vec<&str>)| !n.is_empty())
        .collect();
    v.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    v.into_iter()
        .map(|(lizenz, namen)| LizenzZeile {
            name: if namen.len() == 1 { tr("1 library").into() } else { trf("{n} libraries", &[("n", &namen.len().to_string())]).into() },
            lizenz: lizenz.into(),
            text: namen.join(", ").into(),
        })
        .collect()
}

/// THIRD-PARTY-LICENSES.md where the packages put it, seen from the program:
/// the Windows zip next to it, the packages under share/licenses or
/// share/doc, a source checkout at its root.
fn datei_bei(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let mut kandidaten = vec![dir.join(DATEI)];
    for up in dir.ancestors().skip(1).take(3) {
        kandidaten.push(up.join("share/licenses/nurvoice").join(DATEI));
        kandidaten.push(up.join("share/doc/nurvoice").join(DATEI));
        kandidaten.push(up.join(DATEI));
    }
    kandidaten.into_iter().find(|p| p.is_file())
}

pub fn verbinden(ui: &AppWindow) {
    let l = ui.global::<Lizenzen>();
    l.set_version(nurvoice_base::VERSION.into());
    let (catalog, _) = nm::Catalog::load();
    l.set_modelle(ModelRc::new(VecModel::from(modelle(&catalog))));
    l.set_schriften(ModelRc::new(VecModel::from(schriften())));
    l.set_bibliotheken(ModelRc::new(VecModel::from(bibliotheken(BIBLIOTHEKEN))));
    let datei = std::env::current_exe().ok().and_then(|e| datei_bei(&e.canonicalize().unwrap_or(e)));
    l.set_datei(datei.as_ref().map(|p| p.display().to_string()).unwrap_or_default().into());
    l.on_datei_oeffnen(move || {
        if let Some(p) = &datei {
            crate::daten::oeffnen(&p.to_string_lossy());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_groups_largest_first() {
        let v = bibliotheken("MIT\ta b c\nApache-2.0\tx\nISC\t\n");
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].lizenz.as_str(), v[0].text.as_str()), ("MIT", "a, b, c"));
        assert_eq!(v[1].text.as_str(), "x");
    }

    #[test]
    fn the_shipped_list_has_only_licenses_deny_allows() {
        // scripts/licenses.sh checks the same with cargo deny; this keeps the
        // embedded list from drifting into something AGPL-incompatible
        let deny = include_str!("../../../deny.toml");
        let erlaubt = |id: &str| deny.contains(&format!("\"{id}\""));
        for (lizenz, _) in BIBLIOTHEKEN.lines().filter_map(|l| l.split_once('\t')) {
            // one alternative of an OR whose every AND part is allowed
            let ok = lizenz.replace(['(', ')'], "").split(" OR ").any(|alt| {
                alt.split(" AND ").all(|teil| erlaubt(teil.trim()))
            });
            assert!(ok, "{lizenz}: not allowed by deny.toml");
        }
        assert!(BIBLIOTHEKEN.lines().count() > 3);
    }

    #[test]
    fn every_catalog_model_has_a_line_with_its_maker() {
        for z in modelle(&nm::Catalog::builtin()) {
            assert_ne!(z.lizenz.as_str(), "?", "{}", z.name);
            assert!(z.text.contains("by "), "{}: {}", z.name, z.text);
        }
    }

    #[test]
    fn finds_the_file_where_the_packages_put_it() {
        let d = std::env::temp_dir().join(format!("nv-liz-{}", std::process::id()));
        let exe = d.join("usr/lib/nurvoice/nurvoice-ui");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert_eq!(datei_bei(&exe), None);
        let f = d.join("usr/share/licenses/nurvoice").join(DATEI);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "x").unwrap();
        assert_eq!(datei_bei(&exe), Some(f));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
