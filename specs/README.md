# Format specifications

One self-contained specification per format: detection, file structure, levels and geometry,
pixel data, associated images, properties, quirks, and how lamelle reads it. Each is meant to be
enough to implement a reader without any other code; facts not confirmed on a sample are marked
as such, and each document ends with its open items and public references.

Every spec follows the same outline (Overview, Detection, File structure, Levels and geometry,
Pixel data, Missing data, Associated images, Properties, ICC profile, Quirks, How lamelle reads
it, Compatibility, Open items, References), without the sections a format has nothing for.
The readers are in [`crates/lamelle-core/src/formats/`](../crates/lamelle-core/src/formats/); design
choices common to all formats are in
[ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data).

| Spec | Format | Reader |
|---|---|---|
| [`tiff.md`](tiff.md) | TIFF / BigTIFF container (shared by every TIFF-based format) and generic TIFF | `crates/lamelle-core/src/formats/tiff/`, `crates/lamelle-core/src/formats/generic_tiff/` |
| [`aperio.md`](aperio.md) | Aperio SVS | `crates/lamelle-core/src/formats/aperio/` |
| [`philips_tiff.md`](philips_tiff.md) | Philips TIFF | `crates/lamelle-core/src/formats/philips_tiff/` |
| [`huron.md`](huron.md) | Huron TissueScope TIFF | `crates/lamelle-core/src/formats/huron/` |
| [`leica_scn.md`](leica_scn.md) | Leica SCN | `crates/lamelle-core/src/formats/leica/` |
| [`trestle.md`](trestle.md) | Trestle (MedScan) TIFF | `crates/lamelle-core/src/formats/trestle/` |
| [`ome-tiff.md`](ome-tiff.md) | OME-TIFF, single file, 8-bit RGB | `crates/lamelle-core/src/formats/ome_tiff/` |
| [`argos.md`](argos.md) | ARGOS AVS | `crates/lamelle-core/src/formats/argos/` |
| [`ndpi.md`](ndpi.md) | Hamamatsu NDPI | `crates/lamelle-core/src/formats/ndpi/` |
| [`vms.md`](vms.md) | Hamamatsu VMS (and VMU) | `crates/lamelle-core/src/formats/vms/` |
| [`bif.md`](bif.md) | Roche / Ventana BIF and Ventana TIFF | `crates/lamelle-core/src/formats/bif/` |
| [`mrxs.md`](mrxs.md) | 3DHISTECH MIRAX | `crates/lamelle-core/src/formats/mrxs/` |
| [`dicom.md`](dicom.md) | DICOM VL Whole Slide Microscopy | `crates/lamelle-core/src/formats/dicom/` |
| [`isyntax.md`](isyntax.md) | Philips iSyntax | `crates/lamelle-core/src/formats/isyntax/` |
| [`vsi.md`](vsi.md) | Olympus cellSens VSI | `crates/lamelle-core/src/formats/vsi/` |
| [`czi.md`](czi.md) | Zeiss CZI | `crates/lamelle-core/src/formats/czi/` |
| [`kfb.md`](kfb.md) | KFBio KFB | `crates/lamelle-core/src/formats/kfb/` |
| [`zarr.md`](zarr.md) | OME-Zarr 0.5 on Zarr version 3, 8-bit RGB | `crates/lamelle-core/src/formats/zarr/` |
| [`design-notes.md`](design-notes.md) | not a format: design principles for a WSI reader (I/O, caching, concurrency, decoding, geometry, parity testing) | |
