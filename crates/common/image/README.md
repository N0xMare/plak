# plakous-image

Image sniffing without a runtime. It recognizes png, jpeg, gif and webp from
their leading bytes and reads the dimensions their headers state, refusing a
zero or oversized area. With the `normalize` feature it decodes a tool-result
image within caller-given decode limits and brings it within the tool-result
bounds, downscaling by area averaging. This published-internal crate reads no
files; presenting images stays with its callers.
