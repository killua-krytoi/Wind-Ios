//! Wind-Ios: makes the desktop of Windows 11 look and behave like iOS. SPEC.md says what it does, DESIGN.md how it is built.

// Windows, tasks, Explorer, drawing.
pub mod access;
pub mod explorer;
pub mod gfx;
pub mod glass;
pub mod ico;
pub mod place;
pub mod shell;
pub mod style;
pub mod system;
pub mod ui;

// Pictures of icons.
pub mod backdrop;
pub mod better;
pub mod sign;
pub mod tile;

// Tiles and folders on disk.
pub mod folder;
pub mod store;
pub mod tiles;

// The desktop.
pub mod combine;
pub mod flight;
pub mod veil;
pub mod desk;
pub mod desktop;
pub mod grid;
pub mod layout;
pub mod bags;
pub mod restart;

// Panels and widgets.
pub mod contents;
pub mod frames;
pub mod media;
pub mod menu;
pub mod panel;
pub mod player;
pub mod scene;
pub mod widget;

// The resident program, its child processes, installing.
pub mod app;
pub mod bulk;
pub mod card;
pub mod commands;
pub mod install;
pub mod launch;

// The settings window.
pub mod controls;
pub mod settings;
