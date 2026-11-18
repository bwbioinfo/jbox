ARG JBOX_BASE_IMAGE
FROM ${JBOX_BASE_IMAGE}

# This project uses the toolchain baked into templates/base.Dockerfile.
# Keep rust-toolchain.toml and CI aligned with the base Rust release so a new
# guest can run Cargo without downloading a second compiler. Add only
# project-specific packages or build steps here; shared pins live in the base.
