use futures::channel::mpsc;
use image::{DynamicImage, ImageFormat, RgbaImage};
use std::error::Error;
use std::path::Path;
use std::time::Duration;
use url::Url;

use crate::video::Video;

pub fn main(
    input: &Url,
    output: &Path,
    size_opt: Option<(u32, u32)>,
) -> Result<(), Box<dyn Error>> {
    let (events, _ignored) = mpsc::unbounded();
    let video = Video::open(input, true, events).map_err(|_| "missing required plugin")?;

    let duration = video.duration();
    //TODO: how best to decide time?
    let position = if duration.as_secs_f64() < 20.0 {
        // If less than 20 seconds, divide duration by 2
        duration / 2
    } else {
        // If more than 20 seconds, thumbnail at 10 seconds
        Duration::from_secs(10)
    };
    let mut picture = video.picture_at(position).ok_or("no picture")?;
    for pixel in picture.bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let mut image = RgbaImage::from_raw(picture.width, picture.height, picture.bgra)
        .map(DynamicImage::ImageRgba8)
        .ok_or("failed to convert thumbnail")?;

    if let Some((width, height)) = size_opt {
        image = image.thumbnail(width, height);
    }

    image.save_with_format(output, ImageFormat::Png)?;

    Ok(())
}
