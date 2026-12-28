use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::file::reader::SerializedFileReader;
use parquet::file::reader::FileReader;
fn main() {
    let root = std::env::args().nth(1).unwrap();
    let files = [
        "ext_data/fin/fin_quarterly.parquet",
        "reference/share_capital_daily/2024.parquet",
        "reference/chip_distribution_daily/2024.parquet",
        "ext_data/cb/cb_daily_panel.parquet",
    ];
    for f in files {
        let p = std::path::Path::new(&root).join(f);
        let file = std::fs::File::open(&p).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
        println!("=== {f}");
        for (i, fld) in builder.schema().fields().iter().enumerate() {
            println!("  {i}: {} : {:?}", fld.name(), fld.data_type());
        }
        let file = std::fs::File::open(&p).unwrap();
        let r = SerializedFileReader::new(file).unwrap();
        let meta = r.metadata();
        println!("  rows={} row_groups={}", meta.file_metadata().num_rows(), meta.num_row_groups());
    }
}
