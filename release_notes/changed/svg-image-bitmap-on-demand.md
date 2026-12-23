gpui: Loading an SVG for `img` no longer rasterizes and keeps a bitmap at twice
the document's size. Painting already rasterizes the SVG at its painted size.
`RenderImage::as_bytes` creates the bitmap the first time it is called.
