//! Everything [pyfa-rs](https://github.com/DarkFenX/pyfa-rs) is built from, in one directory.
//!
//! The app wants more than a fitting engine does: names, descriptions, market and meta groups,
//! icons, renders. All of the data is in the export in a shape its database builder already reads,
//! so the tables go out untouched, and the images it would otherwise take from an installed client
//! come off the CDN.
//!
//! ```text
//! <out>/sde/<table>.jsonl             the export tables the builder reads, verbatim
//! <out>/icon/<icon ID>.png            icons of items, market groups, attributes, fighter abilities
//! <out>/render/<graphic ID>.png       renders of ships, structures, drones, fighters, deployables
//! ```
//!
//! `edb-builder --sde <out>/sde` builds the database, and the app's `--imgs <out>` finds the images.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde::Deserialize;

use crate::{
    Dump, Error, FileReport,
    cdn::{self, Cdn},
    dump,
    sde::Export,
};

/// The export tables the database builder reads.
pub const TABLES: [&str; 21] = [
    "_sde",
    "types",
    "groups",
    "categories",
    "typeLists",
    "marketGroups",
    "metaGroups",
    "dogmaAttributes",
    "dogmaEffects",
    "typeDogma",
    "fighterAbilities",
    "fighterAbilitiesByType",
    "dbuffCollections",
    "systemWideEffects",
    "systemDbuffEmitters",
    "appliedProximityEffects",
    "proximityTrap",
    "linkWithShip",
    "dynamicItemAttributes",
    // Not read by the builder, but they are what says which file an icon or a render is.
    "icons",
    "graphics",
];

/// Personalization: skins and the like, thousands of types whose icons the app never shows.
const CATEGORY_PERSONALIZATION: i32 = 2118;
/// Categories whose types are shown as renders: ships, structures, drones, fighters, deployables.
const RENDERED_CATEGORIES: [i32; 5] = [6, 65, 18, 87, 22];
const DOWNLOADS: usize = 8;

/// Write the tables and images to `out_dir`, from the current export and client build.
///
/// `export_zip` is as for [`dump::write_latest`].
pub fn write_latest(out_dir: &Path, export_zip: Option<&Path>) -> Result<Dump, Error> {
    let mut export = dump::open_export(export_zip)?;
    let build_number = export.build_number()?;
    let mut files = write_tables(&mut export, out_dir)?;
    files.extend(write_images(&Cdn::connect()?, &mut export, out_dir)?);
    Ok(Dump { build_number, files })
}

/// Copy [`TABLES`] out of the export into `sde`.
pub fn write_tables(export: &mut Export, out_dir: &Path) -> Result<Vec<FileReport>, Error> {
    create_dir(&out_dir.join("sde"))?;
    TABLES
        .iter()
        .map(|table| {
            let path = format!("sde/{table}.jsonl");
            let written = export.extract(&format!("{table}.jsonl"), &out_dir.join(&path))?;
            Ok(FileReport {
                path,
                written,
                skipped: 0,
            })
        })
        .collect()
}

/// Fetch the icons and renders the app shows into `icon` and `render`. An image the client does
/// not have counts as skipped; a download that fails is an error.
pub fn write_images(cdn: &Cdn, export: &mut Export, out_dir: &Path) -> Result<Vec<FileReport>, Error> {
    let wanted = Wanted::read(export)?;

    let mut icon_files = BTreeMap::new();
    export.read("icons.jsonl", |icon: Icon| {
        if let Some(file) = icon.file {
            icon_files.insert(icon.key, file);
        }
        Ok(())
    })?;
    let mut render_folders = BTreeMap::new();
    export.read("graphics.jsonl", |graphic: Graphic| {
        if let Some(folder) = graphic.icon_folder {
            // Some folders end with a slash, which render paths do not have before the file name.
            render_folders.insert(graphic.key, cdn::normalize(&folder).trim_end_matches('/').to_owned());
        }
        Ok(())
    })?;
    // The largest size of each render the client has.
    let mut renders: BTreeMap<(&str, i32), (u32, &str)> = BTreeMap::new();
    for path in cdn.images() {
        if let Some((folder, graphic, size)) = cdn::parse_render(path) {
            let best = renders.entry((folder, graphic)).or_insert((size, path));
            if size > best.0 {
                *best = (size, path);
            }
        }
    }

    let icons: Vec<Job> = wanted
        .icons
        .iter()
        .map(|icon| Job {
            res_path: icon_files.get(icon).map(String::as_str),
            dest: out_dir.join("icon").join(icon.to_string()),
        })
        .collect();
    let renders: Vec<Job> = wanted
        .renders
        .iter()
        .map(|graphic| Job {
            res_path: render_folders
                .get(graphic)
                .and_then(|folder| renders.get(&(folder.as_str(), *graphic)))
                .map(|render| render.1),
            dest: out_dir.join("render").join(graphic.to_string()),
        })
        .collect();

    Ok(vec![
        download(cdn, "icon", &icons, out_dir)?,
        download(cdn, "render", &renders, out_dir)?,
    ])
}

/// The icons and renders the app shows, by icon and graphic ID.
struct Wanted {
    icons: BTreeSet<i32>,
    renders: BTreeSet<i32>,
}

impl Wanted {
    fn read(export: &mut Export) -> Result<Self, Error> {
        #[derive(Deserialize)]
        struct Group {
            #[serde(rename = "_key")]
            key: i32,
            #[serde(rename = "categoryID")]
            category: i32,
        }

        #[derive(Deserialize)]
        struct Type {
            #[serde(rename = "groupID")]
            group: i32,
            #[serde(default)]
            published: bool,
            #[serde(rename = "iconID")]
            icon: Option<i32>,
            #[serde(rename = "graphicID")]
            graphic: Option<i32>,
        }

        /// Market groups, attributes and fighter abilities all name their icon the same way.
        #[derive(Deserialize)]
        struct Illustrated {
            #[serde(rename = "iconID")]
            icon: Option<i32>,
        }

        let mut categories = BTreeMap::new();
        export.read("groups.jsonl", |group: Group| {
            categories.insert(group.key, group.category);
            Ok(())
        })?;

        let mut icons = BTreeSet::new();
        let mut renders = BTreeSet::new();
        export.read("types.jsonl", |item: Type| {
            let Some(&category) = categories.get(&item.group) else {
                return Ok(());
            };
            if category != CATEGORY_PERSONALIZATION {
                icons.extend(item.icon);
            }
            if item.published && RENDERED_CATEGORIES.contains(&category) {
                renders.extend(item.graphic);
            }
            Ok(())
        })?;
        for table in ["marketGroups.jsonl", "dogmaAttributes.jsonl", "fighterAbilities.jsonl"] {
            export.read(table, |record: Illustrated| {
                icons.extend(record.icon);
                Ok(())
            })?;
        }
        Ok(Self { icons, renders })
    }
}

#[derive(Deserialize)]
struct Icon {
    #[serde(rename = "_key")]
    key: i32,
    #[serde(rename = "iconFile")]
    file: Option<String>,
}

#[derive(Deserialize)]
struct Graphic {
    #[serde(rename = "_key")]
    key: i32,
    #[serde(rename = "iconFolder")]
    icon_folder: Option<String>,
}

/// One image to fetch. `dest` has no extension: it takes the one the client's file has.
struct Job<'a> {
    /// `None` when the export does not say where the image is.
    res_path: Option<&'a str>,
    dest: PathBuf,
}

/// Fetch `jobs` into `dir`, several at a time: there are thousands and each one is small.
fn download(cdn: &Cdn, dir: &str, jobs: &[Job<'_>], out_dir: &Path) -> Result<FileReport, Error> {
    create_dir(&out_dir.join(dir))?;
    let next = AtomicUsize::new(0);
    let written = AtomicUsize::new(0);
    let worker = || -> Result<(), Error> {
        while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
            let Some(res_path) = job.res_path else {
                continue;
            };
            let Some(bytes) = cdn.fetch_image(res_path)? else {
                continue;
            };
            let extension = res_path.rsplit_once('.').map_or("png", |(_, extension)| extension);
            let dest = job.dest.with_extension(extension.to_ascii_lowercase());
            fs::write(&dest, bytes).map_err(|source| Error::Write {
                path: dest.display().to_string(),
                source,
            })?;
            written.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..DOWNLOADS).map(|_| scope.spawn(worker)).collect();
        workers
            .into_iter()
            .try_for_each(|worker| worker.join().expect("an image download panicked"))
    })?;
    let written = written.into_inner();
    Ok(FileReport {
        path: dir.to_owned(),
        written,
        skipped: jobs.len() - written,
    })
}

fn create_dir(dir: &Path) -> Result<(), Error> {
    fs::create_dir_all(dir).map_err(|source| Error::Write {
        path: dir.display().to_string(),
        source,
    })
}
