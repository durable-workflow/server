use std::sync::Arc;

pub(crate) use sqlx_core::row::*;

use crate::column::ColumnIndex;
use crate::error::Error;
use crate::ext::ustr::UStr;
use crate::HashMap;
use crate::protocol::text::{ColumnFlags, ColumnType};
use crate::{protocol, MySql, MySqlColumn, MySqlValueFormat, MySqlValueRef};

/// Implementation of [`Row`] for MySQL.
pub struct MySqlRow {
    pub(crate) row: protocol::Row,
    pub(crate) format: MySqlValueFormat,
    pub(crate) columns: Arc<Vec<MySqlColumn>>,
    pub(crate) column_names: Arc<HashMap<UStr, usize>>,
}

impl Row for MySqlRow {
    type Database = MySql;

    fn columns(&self) -> &[MySqlColumn] {
        &self.columns
    }

    fn try_get_raw<I>(&self, index: I) -> Result<MySqlValueRef<'_>, Error>
    where
        I: ColumnIndex<Self>,
    {
        let index = index.index(self)?;
        let column = &self.columns[index];
        let value = self.row.get(index);

        Ok(MySqlValueRef {
            format: self.format,
            row: Some(&self.row.storage),
            type_info: column.type_info.clone(),
            value,
        })
    }
}

/// A column value for [`MySqlRow::with_value`] (Durable Workflow patch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MySqlRowValue<'a> {
    Null,
    Integer(i64),
    Text(&'a str),
    /// A `DATETIME` or `TIMESTAMP` value as the connection's time zone
    /// shows it.
    DateTime {
        year: u16,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: u8,
        microsecond: u32,
    },
}

impl MySqlRow {
    /// Durable Workflow patch (Server #1683): a copy of this row with one
    /// column's value replaced, encoded as the server encodes that column
    /// in a binary result row. Only binary rows, which prepared statements
    /// return, can be patched. A value the column's type cannot hold is an
    /// error, and this row is unchanged.
    pub fn with_value(&self, column: &str, value: MySqlRowValue<'_>) -> Result<Self, Error> {
        if !matches!(self.format, MySqlValueFormat::Binary) {
            return Err(Error::Protocol("only a binary row can be patched".into()));
        }
        let index = column.index(self)?;
        let type_info = &self.columns[index].type_info;
        let unsigned = type_info.flags.contains(ColumnFlags::UNSIGNED);
        let mismatch = || Error::Protocol(format!("column {column} cannot hold {value:?}"));
        let bytes: Option<Vec<u8>> = match value {
            MySqlRowValue::Null => None,
            MySqlRowValue::Integer(number) => {
                let width = match type_info.r#type {
                    ColumnType::LongLong => 8,
                    ColumnType::Long | ColumnType::Int24 => 4,
                    ColumnType::Short | ColumnType::Year => 2,
                    ColumnType::Tiny => 1,
                    _ => return Err(mismatch()),
                };
                let fits = if width == 8 {
                    !unsigned || number >= 0
                } else {
                    let bits = 8 * width as u32;
                    if unsigned {
                        number >= 0 && number < (1i64 << bits)
                    } else {
                        number >= -(1i64 << (bits - 1)) && number < (1i64 << (bits - 1))
                    }
                };
                if !fits {
                    return Err(mismatch());
                }
                Some(number.to_le_bytes()[..width].to_vec())
            }
            MySqlRowValue::Text(text) => match type_info.r#type {
                ColumnType::VarChar
                | ColumnType::VarString
                | ColumnType::String
                | ColumnType::TinyBlob
                | ColumnType::Blob
                | ColumnType::MediumBlob
                | ColumnType::LongBlob => Some(text.as_bytes().to_vec()),
                _ => return Err(mismatch()),
            },
            MySqlRowValue::DateTime { year, month, day, hour, minute, second, microsecond } => {
                if !matches!(type_info.r#type, ColumnType::Datetime | ColumnType::Timestamp) {
                    return Err(mismatch());
                }
                // As the server sends it: the shortest of the date, the
                // date and time, or both with microseconds, after a length
                // byte that the value range keeps.
                let mut encoded = vec![0];
                if year != 0 || month != 0 || day != 0 || hour != 0 || minute != 0 || second != 0 || microsecond != 0 {
                    encoded.extend_from_slice(&year.to_le_bytes());
                    encoded.extend_from_slice(&[month, day]);
                    if hour != 0 || minute != 0 || second != 0 || microsecond != 0 {
                        encoded.extend_from_slice(&[hour, minute, second]);
                        if microsecond != 0 {
                            encoded.extend_from_slice(&microsecond.to_le_bytes());
                        }
                    }
                }
                encoded[0] = (encoded.len() - 1) as u8;
                Some(encoded)
            }
        };
        let mut storage = bytes::BytesMut::with_capacity(self.row.storage.len() + bytes.as_ref().map_or(0, Vec::len));
        storage.extend_from_slice(&self.row.storage);
        let mut values = self.row.values.clone();
        values[index] = bytes.map(|bytes| {
            let start = storage.len();
            storage.extend_from_slice(&bytes);
            start..storage.len()
        });
        Ok(Self {
            row: protocol::Row { storage: storage.freeze(), values },
            format: self.format,
            columns: self.columns.clone(),
            column_names: self.column_names.clone(),
        })
    }
}

impl ColumnIndex<MySqlRow> for &'_ str {
    fn index(&self, row: &MySqlRow) -> Result<usize, Error> {
        row.column_names
            .get(*self)
            .ok_or_else(|| Error::ColumnNotFound((*self).into()))
            .copied()
    }
}

impl std::fmt::Debug for MySqlRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        debug_row(self, f)
    }
}
