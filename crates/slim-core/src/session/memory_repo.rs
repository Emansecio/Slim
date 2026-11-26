use std::io;

use super::repository::{DurableAppendValidator, DurableRepo};
use super::schema_v2::{DurableRecord, DurableSessionHeader};

pub struct MemoryRepo {
    header: DurableSessionHeader,
    records: Vec<DurableRecord>,
    validator: DurableAppendValidator,
}

impl MemoryRepo {
    pub fn new(header: DurableSessionHeader) -> Self {
        Self {
            header,
            records: Vec::new(),
            validator: DurableAppendValidator::empty(),
        }
    }
}

impl DurableRepo for MemoryRepo {
    fn header(&self) -> &DurableSessionHeader {
        &self.header
    }

    fn records(&self) -> &[DurableRecord] {
        &self.records
    }

    fn append(&mut self, record: DurableRecord) -> io::Result<()> {
        self.validator
            .apply_batch_in_place(&self.records, std::slice::from_ref(&record))?;
        self.records.push(record);
        Ok(())
    }

    fn append_batch(&mut self, records: Vec<DurableRecord>) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        self.validator
            .apply_batch_in_place(&self.records, &records)?;
        self.records.extend(records);
        Ok(())
    }
}
