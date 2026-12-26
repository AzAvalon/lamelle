//! Opens a slide through an `object_store` client you build yourself (feature `object-store`):
//! any store, with your own credentials, retries and middleware. Here a store in memory filled
//! from a local directory, so the example runs without a cloud account; an `AmazonS3Builder`,
//! `GoogleCloudStorageBuilder` or `MicrosoftAzureBuilder` store is used the same way.
//!
//! ```text
//! cargo run --release -p lamelle --features object-store --example custom_store -- tests/data/aperio-j2k JP2K-33003-1.svs
//! ```
//!
//! Every file of the directory is loaded in memory: give it a small one.
//!
//! Multi-file formats (MRXS, VMS, VMU, VSI, DICOM series) find their other files in the store.

use std::{error::Error, path::Path, sync::Arc};

use lamelle::{
    ReadRequest,
    blocking::Slide,
    object_store::{ObjectStoreExt, memory::InMemory, path::Path as ObjPath},
};

/// Puts every file under `dir` into `store`, at its path relative to `root`.
fn fill(
    rt: &tokio::runtime::Runtime,
    store: &InMemory,
    root: &Path,
    dir: &Path,
) -> Result<(), Box<dyn Error>> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            fill(rt, store, root, &path)?;
        } else {
            let key = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = std::fs::read(&path)?;
            rt.block_on(store.put(&ObjPath::parse(key)?, bytes.into()))?;
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        return Err("usage: custom_store ROOT_DIR KEY".into());
    }
    let root = Path::new(&args[1]);
    let store = InMemory::new();
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    fill(&rt, &store, root, root)?;
    let slide = Slide::open_store(Arc::new(store), &args[2])?;

    println!(
        "format {}, {} levels",
        slide.info().flavor,
        slide.levels().len()
    );
    let region = slide.read(
        ReadRequest::builder()
            .location(0, 0)
            .level(slide.levels().len() - 1)
            .size(512, 512)
            .build(),
    )?;
    println!(
        "read {}×{} from the coarsest level",
        region.width(),
        region.height()
    );
    Ok(())
}
