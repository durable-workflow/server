use crate::column::ColumnIndex;
use crate::error::Error;
use crate::message::DataRow;
use crate::statement::PgStatementMetadata;
use crate::value::PgValueFormat;
use crate::type_info::PgType;
use crate::{PgColumn, PgValueRef, Postgres};
use sqlx_core::row::debug_row;
pub(crate) use sqlx_core::row::Row;
use std::sync::Arc;

/// Implementation of [`Row`] for PostgreSQL.
pub struct PgRow {
    pub(crate) data: DataRow,
    pub(crate) format: PgValueFormat,
    pub(crate) metadata: Arc<PgStatementMetadata>,
}

impl Row for PgRow {
    type Database = Postgres;

    fn columns(&self) -> &[PgColumn] {
        &self.metadata.columns
    }

    fn try_get_raw<I>(&self, index: I) -> Result<PgValueRef<'_>, Error>
    where
        I: ColumnIndex<Self>,
    {
        let index = index.index(self)?;
        let column = &self.metadata.columns[index];
        let value = self.data.get(index);

        Ok(PgValueRef {
            format: self.format,
            row: Some(&self.data.storage),
            type_info: column.type_info.clone(),
            value,
        })
    }
}

/// A column value for [`PgRow::with_value`] (Durable Workflow patch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgRowValue<'a> {
    Null,
    Integer(i64),
    Text(&'a str),
    /// A `timestamp` or `timestamptz` value, in microseconds since
    /// 2000-01-01 00:00:00 (UTC for `timestamptz`).
    Timestamp(i64),
}

impl PgRow {
    /// Durable Workflow patch (Server #1683): a copy of this row with one
    /// column's value replaced, encoded as the server encodes that column
    /// in a binary data row. Only binary rows, which prepared statements
    /// return, can be patched. A value the column's type cannot hold is an
    /// error, and this row is unchanged.
    pub fn with_value(&self, column: &str, value: PgRowValue<'_>) -> Result<Self, Error> {
        if !matches!(self.format, PgValueFormat::Binary) {
            return Err(Error::Protocol("only a binary row can be patched".into()));
        }
        let index = column.index(self)?;
        let mismatch = || Error::Protocol(format!("column {column} cannot hold {value:?}"));
        let bytes: Option<Vec<u8>> = match (value, &self.metadata.columns[index].type_info.0) {
            (PgRowValue::Null, _) => None,
            (PgRowValue::Integer(number), PgType::Int8) => Some(number.to_be_bytes().to_vec()),
            (PgRowValue::Integer(number), PgType::Int4) => {
                Some(i32::try_from(number).map_err(|_| mismatch())?.to_be_bytes().to_vec())
            }
            (PgRowValue::Integer(number), PgType::Int2) => {
                Some(i16::try_from(number).map_err(|_| mismatch())?.to_be_bytes().to_vec())
            }
            (PgRowValue::Text(text), PgType::Text | PgType::Varchar | PgType::Name) => {
                Some(text.as_bytes().to_vec())
            }
            (PgRowValue::Timestamp(micros), PgType::Timestamp | PgType::Timestamptz) => {
                Some(micros.to_be_bytes().to_vec())
            }
            _ => return Err(mismatch()),
        };
        let mut storage = sqlx_core::bytes::BytesMut::with_capacity(
            self.data.storage.len() + bytes.as_ref().map_or(0, Vec::len),
        );
        storage.extend_from_slice(&self.data.storage);
        let mut values = self.data.values.clone();
        values[index] = match bytes {
            None => None,
            Some(bytes) => {
                let start = u32::try_from(storage.len()).map_err(|_| mismatch())?;
                storage.extend_from_slice(&bytes);
                let end = u32::try_from(storage.len()).map_err(|_| mismatch())?;
                Some(start..end)
            }
        };
        Ok(Self {
            data: DataRow { storage: storage.freeze(), values },
            format: self.format,
            metadata: self.metadata.clone(),
        })
    }
}

impl ColumnIndex<PgRow> for &'_ str {
    fn index(&self, row: &PgRow) -> Result<usize, Error> {
        row.metadata
            .column_names
            .get(*self)
            .ok_or_else(|| Error::ColumnNotFound((*self).into()))
            .copied()
    }
}

impl std::fmt::Debug for PgRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        debug_row(self, f)
    }
}
