use qb_data::{DataManager, dataset::register_from_file};
use std::{
    fs,
    path::{Path, PathBuf},
};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn demo_sector_arrow_matches_parquet() {
    let root =
        TempDir(std::env::temp_dir().join(format!("qb-demo-sector-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../examples/demo-workspace/data");

    let normalize = |format| {
        let datasets = root.0.join(format);
        let manager = DataManager::open(&root.0.join("registry.toml"))
            .unwrap()
            .with_datasets_dir(datasets.clone())
            .unwrap();
        let info = register_from_file(
            &manager,
            "demo_sector",
            None,
            "demo_us_daily".into(),
            &data.join(format!("demo_sector.{format}")),
        )
        .unwrap();
        assert_eq!(info.fields, ["sector"]);
        assert_eq!(info.row_count, 10);
        fs::read(datasets.join("demo_sector/data.parquet")).unwrap()
    };
    assert_eq!(normalize("arrow"), normalize("parquet"));
}
