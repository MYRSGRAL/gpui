gpui: Leave out images inside an SVG that would need more than 512 MiB to
decode, instead of aborting the process when the allocation fails.
