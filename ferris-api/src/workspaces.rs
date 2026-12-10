//! The **Data** Desk workspace, declared by `ferris-api`.
//!
//! A pure declaration: the module builds the [`WorkspaceSpec`] and hands it to
//! the framework registry under this crate's owner id. No I/O, and no dependency
//! on whether every DocType it links is registered — the host's
//! `register_workspace_catalog()` invokes this after the DocType catalog
//!.
//!
//! The sidebar mirrors §6.5. `File` is the one link whose DocType this crate
//! does **not** declare: `ferris-files` owns it (§14.5 decision 4). That
//! separation is deliberate — *who declares a link* is not *who implements the
//! DocType* — and it is why this file's test hard-codes the expected links
//! instead of comparing against this crate's own metas.
#![allow(clippy::doc_markdown)]

use ferris_core::workspaces::{
    FERRIS_FOLDER, WorkspaceItemSpec as Item, WorkspaceRegistration, WorkspaceSet, WorkspaceSpec,
};

/// Registry owner: the crate id. Re-registering under it replaces this crate's
/// previous layout, so a hot reload never leaves stale links behind.
pub const OWNER: &str = "ferris-api";

/// The links the Data workspace draws, in sidebar order: the direct DocTypes,
/// then the Naming and Logs groups.
#[must_use]
pub fn data_workspace() -> WorkspaceSpec {
    WorkspaceSpec::new("data", "Data")
        .module(crate::doctypes::DATA_MODULE)
        .icon("Database")
        .folder(FERRIS_FOLDER)
        .item(Item::doctype("File"))
        .group(
            "Naming",
            vec![
                Item::doctype("Document Naming Rule"),
                Item::doctype("Document Naming Settings"),
            ],
        )
}

/// The **Desk** workspace: the framework's own Desk-surface DocTypes (`Tag`,
/// `Todo`).
///
/// The `Desk` module exists so those DocTypes have a home; declaring the
/// workspace here claims the module, which keeps the API from deriving a loose
/// icon for it and puts it inside the **Ferris** folder with the rest of the
/// framework surface.
#[must_use]
pub fn desk_workspace() -> WorkspaceSpec {
    WorkspaceSpec::new("desk", "Desk")
        .module(crate::doctypes::DESK_MODULE)
        .icon("LayoutDashboard")
        .folder(FERRIS_FOLDER)
        .item(Item::doctype("Tag"))
        .item(Item::doctype("ToDo"))
}

/// The **File** workspace: the `File` DocType, declared by `ferris-files` and
/// linked here like the Data workspace already does.
///
/// Claiming the module keeps `ferris-files` free of a desk declaration while
/// still filing the icon inside the **Ferris** folder instead of leaving a loose
/// one on the grid.
#[must_use]
pub fn file_workspace() -> WorkspaceSpec {
    WorkspaceSpec::new("file", "File")
        .module("File")
        .icon("File")
        .folder(FERRIS_FOLDER)
        .item(Item::doctype("File"))
}

/// Register this crate's Desk workspaces, returning the names and any
/// validation warnings.
///
/// Idempotent per owner (the framework replaces this owner's previous layout).
#[must_use]
pub fn register_workspaces() -> WorkspaceRegistration {
    WorkspaceSet::default()
        .workspace(data_workspace())
        .workspace(desk_workspace())
        .workspace(file_workspace())
        .register(OWNER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_registers_the_data_and_desk_workspaces() {
        let registration = register_workspaces();
        assert_eq!(registration.names, vec!["data", "desk", "file"]);
        assert!(
            registration.warnings.is_empty(),
            "{:?}",
            registration.warnings
        );
    }

    #[test]
    fn data_links_the_data_doctypes_plus_the_file_link() {
        let ws = data_workspace();
        let mut linked = Vec::new();
        for item in &ws.items {
            item.collect_doctypes(&mut linked);
        }
        let mut expected = vec!["Document Naming Rule", "Document Naming Settings", "File"];
        linked.sort_unstable();
        expected.sort_unstable();
        assert_eq!(linked, expected);

        // Every Data DocType this crate declares is linked; `File` is the only
        // link backed by another crate.
        for meta in crate::doctypes::data_doctype_metas() {
            if meta.module == crate::doctypes::DATA_MODULE {
                assert!(
                    linked.contains(&meta.name.as_str()),
                    "{} is not linked",
                    meta.name
                );
            }
        }
    }

    /// The two extra workspaces claim their modules and live in the host's
    /// folder, so the desk shows one Ferris folder instead of loose icons.
    #[test]
    fn desk_and_file_are_filed_under_the_ferris_folder() {
        let desk = desk_workspace();
        assert_eq!(desk.name, "desk");
        assert_eq!(desk.module, crate::doctypes::DESK_MODULE);
        assert_eq!(desk.folder.as_deref(), Some(FERRIS_FOLDER));

        let file = file_workspace();
        assert_eq!(file.name, "file");
        assert_eq!(file.module, "File");
        assert_eq!(file.folder.as_deref(), Some(FERRIS_FOLDER));

        for ws in [desk, file] {
            let mut linked = Vec::new();
            for item in &ws.items {
                item.collect_doctypes(&mut linked);
            }
            assert!(!linked.is_empty(), "{} links nothing", ws.name);
        }
    }
}
