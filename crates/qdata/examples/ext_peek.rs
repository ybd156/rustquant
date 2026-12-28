use arrow_array::{Array, LargeStringArray};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

fn main() {
    let root = std::env::var("RUSTQUANT_DATA_ROOT")
        .unwrap_or_else(|_| "D:/Documents/量化学习/行情/quant_data_v2".to_string());
    let path = format!("{root}/ext_data/fin/fin_quarterly.parquet");
    let f = std::fs::File::open(&path).unwrap();
    let mut r = ParquetRecordBatchReaderBuilder::try_new(f)
        .unwrap()
        .with_batch_size(5)
        .build()
        .unwrap();
    let b = r.next().unwrap().unwrap();
    for name in ["SECURITY_CODE", "REPORTDATE", "NOTICE_DATE", "QDATE"] {
        let c = b.column_by_name(name).unwrap();
        let a = c.as_any().downcast_ref::<LargeStringArray>().unwrap();
        let vals: Vec<Option<&str>> = (0..a.len())
            .map(|i| if a.is_null(i) { None } else { Some(a.value(i)) })
            .collect();
        println!("{name}: {:?}", vals);
    }
}
