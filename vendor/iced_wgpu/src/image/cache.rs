use crate::core::{self, Size};
use crate::image::atlas::{self, Atlas};

use std::sync::Arc;

#[derive(Debug)]
pub struct Cache {
    atlas: Option<Atlas>,
    backend: wgpu::Backend,
    layout: Arc<wgpu::BindGroupLayout>,
    #[cfg(feature = "image")]
    raster: crate::image::raster::Cache,
    #[cfg(feature = "svg")]
    vector: crate::image::vector::Cache,
}

impl Cache {
    pub fn new(
        backend: wgpu::Backend,
        layout: Arc<wgpu::BindGroupLayout>,
    ) -> Self {
        Self {
            atlas: None,
            backend,
            layout,
            #[cfg(feature = "image")]
            raster: crate::image::raster::Cache::default(),
            #[cfg(feature = "svg")]
            vector: crate::image::vector::Cache::default(),
        }
    }

    pub fn bind_group(&self) -> Option<&wgpu::BindGroup> {
        self.atlas.as_ref().map(Atlas::bind_group)
    }

    pub fn layer_count(&self) -> usize {
        self.atlas.as_ref().map_or(0, Atlas::layer_count)
    }

    #[cfg(feature = "image")]
    pub fn measure_image(&mut self, handle: &core::image::Handle) -> Size<u32> {
        self.raster.load(handle).dimensions()
    }

    #[cfg(feature = "svg")]
    pub fn measure_svg(&mut self, handle: &core::svg::Handle) -> Size<u32> {
        self.vector.load(handle).viewport_dimensions()
    }

    #[cfg(feature = "image")]
    pub fn upload_raster(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        handle: &core::image::Handle,
    ) -> Option<&atlas::Entry> {
        let atlas = self.atlas.get_or_insert_with(|| Atlas::new(device, self.backend, Arc::clone(&self.layout)));
        self.raster.upload(device, encoder, handle, atlas)
    }

    #[cfg(feature = "svg")]
    pub fn upload_vector(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        handle: &core::svg::Handle,
        color: Option<core::Color>,
        size: [f32; 2],
        scale: f32,
    ) -> Option<&atlas::Entry> {
        let atlas = self.atlas.get_or_insert_with(|| Atlas::new(device, self.backend, Arc::clone(&self.layout)));
        self.vector.upload(
            device,
            encoder,
            handle,
            color,
            size,
            scale,
            atlas,
        )
    }

    pub fn trim(&mut self, has_images: bool) {
        let Some(atlas) = &mut self.atlas else { return; };
        if has_images {
            #[cfg(feature = "image")]
            self.raster.trim(atlas);
            #[cfg(feature = "svg")]
            self.vector.trim(atlas);
        } else {
            #[cfg(feature = "image")]
            { self.raster = crate::image::raster::Cache::default(); }
            #[cfg(feature = "svg")]
            { self.vector = crate::image::vector::Cache::default(); }
        }

        if !has_images || atlas.is_empty() {
            if std::env::var_os("TERRALINK_PERF_LOG").is_some() {
                eprintln!("image_atlas_released");
            }
            self.atlas = None;
        }
    }
}
