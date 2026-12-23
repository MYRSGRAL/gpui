gpui_renderer_wgpu: Fit atlas pages to images of one size, such as a grid of thumbnails.
Each page after the first full-size one now ends with its last whole image: a page of four
356x356 images takes 52% of the texture memory it took before.
