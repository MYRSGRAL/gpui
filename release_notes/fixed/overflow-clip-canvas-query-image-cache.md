gpui: Clip the overflow of `canvas`, `container_query` and `image_cache`
elements at the inner edge of the painted border when rounding to device pixels
makes the border wider, as for other elements. Content showed through the
innermost pixel of translucent and dashed borders and received clicks there, for
example with a 1px border at a scale factor of 1.75.
