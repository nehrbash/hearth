pub mod activity;
pub mod activity_panel;
pub mod animation;
pub mod animation_demo;
pub mod bar_runtime;
pub mod bar_status;
pub mod config;
pub mod gpu;
pub mod owner;
pub mod owner_panel;
pub mod panel;
pub mod protocol;
pub mod render;
pub mod runner;
pub mod scene;
pub mod text;
pub mod wayland;

pub mod effects;
pub mod workspace_panel;
pub mod workspaces;

pub mod binding;
pub mod builder;
pub mod reactive;
pub mod scene_data;

pub mod capture;
pub mod channels;
pub mod interactive;
pub mod layout;
pub mod resources;
pub mod service_stream;
pub mod services;
pub mod tasks;
pub mod upower;

pub mod guix_actions;
pub mod hub;
pub mod hub_client;
pub mod hypr_dispatch;
pub mod idle;
pub mod legacy;
pub mod mpris;
pub mod network;
pub mod path;
pub mod recording;
pub mod share;
pub mod syncthing;
pub mod tailscale;
pub mod wallpaper;
pub mod weather;

pub mod bluetooth;
pub mod bluetooth_agent;
pub mod notifications;

pub mod audio;
pub mod audio_pipewire;

pub mod clipboard;
pub mod conversation_window;
pub mod desktop_panel;
pub mod desktop_utilities;
pub mod display;
mod display_config;
pub mod icons;
pub mod image_data;
pub mod liveness;
pub mod notification_fullscreen;
pub mod notification_images;
pub mod pam;
pub mod session_lock;
pub mod stage_overlay;
pub mod tray;
pub(crate) mod window_host;
