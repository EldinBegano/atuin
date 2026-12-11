//! The ids harnesses give messages and sessions, as `messages` stores them.
//!
//! Most harnesses name them with UUIDs, whose text takes 36 bytes and whose bytes take 16. A UUID
//! written the way [`Uuid`] writes one is stored as its bytes, and any other id as its text. The
//! choice is a function of the text alone, so a stored id reads back as exactly the text written,
//! and two ids are equal in SQL exactly when their texts are. Queries bind and read these
//! columns as [`StoredId`]: binding the text would never match a UUID stored as bytes.

use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::sqlite::{SqliteArgumentsBuffer, SqliteTypeInfo, SqliteValueRef};
use sqlx::{Decode, Encode, Sqlite, Type, ValueRef as _};
use uuid::Uuid;

/// SQL for the text of the id stored in `$column`, as [`StoredId`] reads it back.
macro_rules! stored_id_text {
    ($column:literal) => {
        concat!(
            "CASE typeof(",
            $column,
            ") WHEN 'blob' THEN lower(substr(hex(",
            $column,
            "), 1, 8) || ",
            "'-' || substr(hex(",
            $column,
            "), 9, 4) || '-' || substr(hex(",
            $column,
            "), 13, 4) || ",
            "'-' || substr(hex(",
            $column,
            "), 17, 4) || '-' || substr(hex(",
            $column,
            "), 21)) ELSE ",
            $column,
            " END"
        )
    };
}
pub(super) use stored_id_text;

/// An id a harness gave a message or session, as `messages` stores it: its 16 bytes when it is a
/// UUID in lowercase hyphenated form, else its text. Bind it as `StoredId(&str)`, and read it as
/// `StoredId<String>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct StoredId<S = String>(pub(super) S);

impl<S: AsRef<str>> StoredId<S> {
    /// The UUID's bytes, when the id is one that reads back as the same text.
    pub(super) fn packed(&self) -> Option<[u8; 16]> {
        let text = self.0.as_ref();
        let uuid = Uuid::try_parse(text).ok()?;
        let mut canonical = Uuid::encode_buffer();
        (uuid.hyphenated().encode_lower(&mut canonical) == text).then(|| uuid.into_bytes())
    }
}

impl StoredId {
    pub(super) fn into_inner(self) -> String {
        self.0
    }

    fn unpacked(bytes: &[u8]) -> Result<Self, uuid::Error> {
        Ok(Self(Uuid::from_slice(bytes)?.hyphenated().to_string()))
    }
}

impl<S: AsRef<str>> Type<Sqlite> for StoredId<S> {
    fn type_info() -> SqliteTypeInfo {
        <str as Type<Sqlite>>::type_info()
    }

    fn compatible(ty: &SqliteTypeInfo) -> bool {
        // Text or blob: the id is stored as one or the other.
        <[u8] as Type<Sqlite>>::compatible(ty)
    }
}

impl<S: AsRef<str>> Encode<'_, Sqlite> for StoredId<S> {
    fn encode_by_ref(&self, args: &mut SqliteArgumentsBuffer) -> Result<IsNull, BoxDynError> {
        match self.packed() {
            Some(bytes) => <Vec<u8> as Encode<'_, Sqlite>>::encode(bytes.to_vec(), args),
            None => <String as Encode<'_, Sqlite>>::encode(self.0.as_ref().to_owned(), args),
        }
    }
}

impl<'r> Decode<'r, Sqlite> for StoredId {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        if *value.type_info() == <[u8] as Type<Sqlite>>::type_info() {
            let bytes = <&[u8] as Decode<'r, Sqlite>>::decode(value)?;
            return Ok(Self::unpacked(bytes)?);
        }
        Ok(Self(<String as Decode<'r, Sqlite>>::decode(value)?))
    }
}

impl<S: AsRef<str>> rusqlite::ToSql for StoredId<S> {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, Value, ValueRef};
        Ok(match self.packed() {
            Some(bytes) => ToSqlOutput::Owned(Value::Blob(bytes.to_vec())),
            None => ToSqlOutput::Borrowed(ValueRef::Text(self.0.as_ref().as_bytes())),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use atuin_common::db;
    use atuin_common::db::sqlite::Sqlite as SqliteDb;
    use proptest::prelude::*;
    use rstest::rstest;
    use uuid::Uuid;

    use super::StoredId;

    #[rstest]
    #[case::uuid("0191d3c5-8a3e-7d1c-9f00-1a2b3c4d5e6f", true)]
    #[case::uppercase("0191D3C5-8A3E-7D1C-9F00-1A2B3C4D5E6F", false)]
    #[case::simple("0191d3c58a3e7d1c9f001a2b3c4d5e6f", false)]
    #[case::braced("{0191d3c5-8a3e-7d1c-9f00-1a2b3c4d5e6f}", false)]
    #[case::urn("urn:uuid:0191d3c5-8a3e-7d1c-9f00-1a2b3c4d5e6f", false)]
    #[case::synthetic("syn-4234125ad08989ac", false)]
    #[case::subagent("agent-ae21ef71b2cddf4d6", false)]
    #[case::empty("", false)]
    fn packs_only_a_uuid_that_reads_back_as_the_same_text(#[case] text: &str, #[case] packs: bool) {
        assert_eq!(StoredId(text).packed().is_some(), packs);
    }

    fn id() -> impl Strategy<Value = String> {
        prop_oneof![
            any::<u128>().prop_map(|n| Uuid::from_u128(n).hyphenated().to_string()),
            any::<u128>().prop_map(|n| Uuid::from_u128(n).hyphenated().to_string().to_uppercase()),
            "[0-9a-f-]{0,40}",
            ".{0,40}",
        ]
    }

    /// Stored through rusqlite and found and read through sqlx, every id comes back as the text
    /// written, which [`stored_id_text`] renders too. It is stored as bytes exactly when
    /// [`StoredId::packed`] says.
    #[rstest]
    fn ids_read_back_as_written() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let location = format!("file:stored-id-{}?mode=memory&cache=shared", Uuid::now_v7());
        let db = rt.block_on(SqliteDb::builder(OsStr::new(&location)).open()).unwrap();
        let conn = rusqlite::Connection::open(&location).unwrap();
        conn.execute_batch("CREATE TABLE ids (id TEXT)").unwrap();
        proptest!(|(text in id())| {
            conn.execute("DELETE FROM ids", []).unwrap();
            conn.execute("INSERT INTO ids VALUES (?)", [StoredId(text.as_str())]).unwrap();
            let (read, kind, rendered): (StoredId, String, String) = rt
                .block_on(
                    db::query_as(concat!(
                        "SELECT id, typeof(id), ",
                        stored_id_text!("id"),
                        " FROM ids WHERE id = ?"
                    ))
                    .bind(StoredId(text.as_str()))
                    .fetch_one(db.pool()),
                )
                .unwrap();
            prop_assert_eq!(&read.0, &text);
            prop_assert_eq!(&rendered, &text);
            prop_assert_eq!(kind == "blob", StoredId(text.as_str()).packed().is_some());
        });
    }
}
