#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

#[cfg(all(target_os = "linux", feature = "vaapi"))]
mod h264;
#[cfg(windows)]
mod media_foundation;
#[cfg(any(windows, all(target_os = "linux", feature = "vaapi")))]
mod nv12;
#[cfg(all(target_os = "linux", feature = "vaapi"))]
mod vaapi;

#[cfg(any(windows, all(target_os = "linux", feature = "vaapi")))]
pub use ironrdp_egfx::decode::YuvMatrix;
#[cfg(windows)]
pub use media_foundation::MediaFoundationH264Decoder;
#[cfg(all(target_os = "linux", feature = "vaapi"))]
pub use vaapi::{DmabufPicture, VaapiH264Decoder, VaapiPicture};
