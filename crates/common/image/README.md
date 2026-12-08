# plakous-image

Image sniffing without a runtime. It recognizes png, jpeg, gif and webp from
their leading bytes and reads the dimensions their headers state, refusing a
zero or oversized area. This published-internal crate reads no files;
presenting images stays with its callers.
