use clap::{Parser, Subcommand};
use color_eyre::eyre::OptionExt;
use tokio::sync::mpsc;
use warp::Filter;

const ROWS_PER_PAGE: i32 = 50;
const SAMPLE_DB: &[u8] = include_bytes!("../sample.sqlite3");

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    #[clap(subcommand)]
    db: Command,

    /// The address to bind to.
    #[arg(short, long, env, default_value = "127.0.0.1:3030")]
    address: String,

    /// Timeout duration for queries sent from the query page.
    #[clap(short, long, env, default_value = "5secs")]
    timeout: humantime::Duration,

    /// Base path to be provided to the UI. [e.g /sql-studio]
    #[clap(short, long, env)]
    base_path: Option<String>,

    /// Don't open URL in the system browser.
    #[clap(long, env)]
    no_browser: bool,

    /// Don't show the shutdown button in the UI.
    #[clap(long, env)]
    no_shutdown: bool,

    /// Require logging in with these credentials. [e.g admin:secret]
    #[clap(long, env)]
    auth: Option<auth::Credentials>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// A local SQLite database.
    Sqlite {
        /// Path to the sqlite database file. [use the path "preview" if you don't have an sqlite db at
        /// hand, a sample db will be created for you]
        #[arg(env)]
        database: String,
    },

    /// A libSQL database.
    Libsql {
        /// Path to a local SQLite database file, or the URL of a libSQL server.
        #[arg(env)]
        database: String,

        /// libSQL authentication token. [only used when connecting to a server]
        #[arg(env)]
        auth_token: Option<String>,
    },

    /// A PostgreSQL database.
    Postgres {
        /// PostgreSQL connection url [postgresql://postgres:postgres@127.0.0.1/sample]
        #[arg(env)]
        url: String,

        /// PostgreSQL schema
        #[arg(short, long, env, default_value = "public")]
        schema: String,
    },

    /// A MySQL/MariaDB database.
    Mysql {
        /// mysql connection url [mysql://user:password@localhost/sample]
        #[arg(env)]
        url: String,
    },

    /// A local DuckDB database.
    Duckdb {
        /// Path to the the duckdb file.
        #[arg(env)]
        database: String,
    },

    /// A local Parquet file.
    Parquet {
        /// Path to the parquet file.
        #[arg(env)]
        file: String,
    },

    /// A local CSV file.
    Csv {
        /// Path to the CSV file.
        #[arg(env)]
        file: String,
    },

    /// A ClickHouse database.
    Clickhouse {
        /// Address to the clickhouse server.
        #[arg(env, default_value = "http://localhost:8123")]
        url: String,

        /// User we want to authentticate as.
        #[arg(env, default_value = "default")]
        user: String,

        /// Password we want to authentticate with.
        #[arg(env, default_value = "")]
        password: String,

        /// Name of the database.
        #[arg(env, default_value = "default")]
        database: String,
    },

    /// A Microsoft SQL Server database.
    Mssql {
        /// ADO.NET connection string.
        connection: String,
    },
}

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let filter = std::env::var("RUST_LOG")
        .unwrap_or_else(|_| "tracing=info,warp=debug,sql_studio=debug".to_owned());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .init();

    let args = Args::parse();

    let db = match args.db {
        Command::Sqlite { database } => {
            AllDbs::Sqlite(sqlite::Db::open(database, args.timeout.into()).await?)
        }
        Command::Libsql {
            database,
            auth_token,
        } => AllDbs::Libsql(libsql::Db::open(database, auth_token, args.timeout.into()).await?),
        Command::Postgres { url, schema } => {
            AllDbs::Postgres(postgres::Db::open(url, schema, args.timeout.into()).await?)
        }
        Command::Mysql { url } => AllDbs::Mysql(mysql::Db::open(url, args.timeout.into()).await?),
        Command::Duckdb { database } => {
            AllDbs::Duckdb(duckdb::Db::open(database, args.timeout.into()).await?)
        }
        Command::Parquet { file } => {
            AllDbs::Parquet(parquet::Db::open(file, args.timeout.into()).await?)
        }
        Command::Csv { file } => AllDbs::Csv(csv::Db::open(file, args.timeout.into()).await?),
        Command::Clickhouse {
            url,
            user,
            password,
            database,
        } => AllDbs::Clickhouse(Box::new(
            clickhouse::Db::open(url, user, password, database, args.timeout.into()).await?,
        )),
        Command::Mssql { connection } => {
            AllDbs::MsSql(mssql::Db::open(connection, args.timeout.into()).await?)
        }
    };

    let mut index_html = statics::get_index_html()?;
    if let Some(ref base_path) = args.base_path {
        let base = format!(r#"<meta name="BASE_PATH" content="{base_path}" />"#);
        index_html = index_html.replace(r#"<!-- __BASE__ -->"#, &base);
        index_html = index_html.replace("/__ASSETS_PATH__", base_path);
    } else {
        index_html = index_html.replace("/__ASSETS_PATH__", "");
    }

    let (shutdown_tx, mut shutdown_rx) = mpsc::channel(1);

    let api = handlers::routes(db, args.no_shutdown, args.auth.is_some(), shutdown_tx);
    let api = match args.auth {
        Some(credentials) => {
            let auth = auth::Auth::new(credentials);
            auth::routes(auth.clone())
                .or(auth::session(auth).and(api))
                .map(warp::Reply::into_response)
                .boxed()
        }
        None => api.map(warp::Reply::into_response).boxed(),
    };
    let api = warp::path("api").and(api.recover(rejections::handle_rejection));
    let homepage = statics::homepage(index_html.clone());
    let statics = statics::routes(
        match args.base_path.as_ref() {
            Some(base) => base,
            None => "",
        }
        .to_owned(),
    );

    let routes = api
        .or(statics)
        .or(homepage)
        .recover(rejections::handle_rejection)
        .with(warp::log::custom(log_request));

    if args.base_path.is_none() && !args.no_browser {
        let res = open::that(format!("http://{}", args.address));
        tracing::info!("tried to open in browser: {res:?}");
    }

    let routes = if let Some(ref base_path) = args.base_path {
        let path = base_path
            .strip_prefix("/")
            .ok_or_eyre("base path should have a forward slash (/) prefix")?;
        warp::path(path.to_owned()).and(routes).boxed()
    } else {
        routes.boxed()
    };

    let address = args.address.parse::<std::net::SocketAddr>()?;
    tracing::info!("listening on http://{address}");
    warp::serve(routes)
        .bind(address)
        .await
        .graceful(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                        println!();
                }
                _ = shutdown_rx.recv() => {
                    tracing::info!("received shutdown signal")
                }
            }
        })
        .run()
        .await;
    tracing::info!("shutting down...");

    Ok(())
}

fn log_request(info: warp::log::Info) {
    let line = format!(
        "{} {} {} {:?}",
        info.method(),
        info.path(),
        info.status().as_u16(),
        info.elapsed()
    );
    if info.path().contains("/api") {
        tracing::info!(target: "sql_studio::http", "{line}");
    } else {
        tracing::debug!(target: "sql_studio::http", "{line}");
    }
}

macro_rules! sql {
    ($($arg:tt)*) => {{
        let sql = indoc::formatdoc!($($arg)*);
        tracing::debug!(target: "sql_studio::sql", "{}", sql.trim_end());
        sql
    }};
}

mod statics {
    use crate::helpers;
    use std::path::Path;

    use color_eyre::eyre::OptionExt;
    use include_dir::{Dir, include_dir};
    use warp::{
        Filter,
        http::{
            Response,
            header::{CACHE_CONTROL, CONTENT_TYPE},
        },
    };

    static STATIC_DIR: Dir = include_dir!("ui/dist");

    async fn send_file(
        path: warp::path::Tail,
        base_path_replacer: String,
    ) -> Result<impl warp::Reply, warp::Rejection> {
        let path = Path::new(path.as_str());
        let file = STATIC_DIR
            .get_file(path)
            .ok_or_else(warp::reject::not_found)?;

        let content_type = match file.path().extension() {
            Some(ext) if ext == "css" => "text/css",
            Some(ext) if ext == "svg" => "image/svg+xml",
            Some(ext) if ext == "js" => "text/javascript",
            Some(ext) if ext == "html" => "text/html",
            _ => "application/octet-stream",
        };

        let resp = Response::builder()
            .header(CONTENT_TYPE, content_type)
            .header(CACHE_CONTROL, "max-age=3600, must-revalidate")
            .body(match file.contents_utf8() {
                Some(c) => c
                    .replace("/__ASSETS_PATH__", &base_path_replacer)
                    .into_bytes(),
                None => file.contents().to_vec(),
            })
            .unwrap();

        Ok(resp)
    }

    pub fn get_index_html() -> color_eyre::Result<String> {
        let file = STATIC_DIR
            .get_file("index.html")
            .ok_or_eyre("could not find index.html")?;

        Ok(file
            .contents_utf8()
            .ok_or_eyre("contents of index.html is not utf-8")?
            .to_owned())
    }

    pub fn homepage(
        file: String,
    ) -> impl Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
        warp::get().and(helpers::with_state(&file)).map(|file| {
            Response::builder()
                .header(CONTENT_TYPE, "text/html")
                .body(file)
                .unwrap()
        })
    }

    pub fn routes(
        base_path_replacer: String,
    ) -> impl Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
        warp::path::tail()
            .and(helpers::with_state(&base_path_replacer))
            .and_then(send_file)
    }
}

trait Database: Sized + Clone + Send {
    fn overview(
        &self,
    ) -> impl std::future::Future<Output = color_eyre::Result<responses::Overview>> + Send;

    fn tables(
        &self,
    ) -> impl std::future::Future<Output = color_eyre::Result<responses::Tables>> + Send;

    fn table(
        &self,
        name: String,
    ) -> impl std::future::Future<Output = color_eyre::Result<responses::Table>> + Send;

    fn table_data(
        &self,
        name: String,
        page: i32,
    ) -> impl std::future::Future<Output = color_eyre::Result<responses::TableData>> + Send;

    fn tables_with_columns(
        &self,
    ) -> impl std::future::Future<Output = color_eyre::Result<responses::TablesWithColumns>> + Send;

    fn query(
        &self,
        query: String,
    ) -> impl std::future::Future<Output = color_eyre::Result<responses::Query>> + Send;

    fn erd(&self) -> impl std::future::Future<Output = color_eyre::Result<responses::Erd>> + Send;
}

#[derive(Clone)]
enum AllDbs {
    Sqlite(sqlite::Db),
    Libsql(libsql::Db),
    Postgres(postgres::Db),
    Mysql(mysql::Db),
    Duckdb(duckdb::Db),
    Parquet(parquet::Db),
    Csv(csv::Db),
    Clickhouse(Box<clickhouse::Db>),
    MsSql(mssql::Db),
}

impl Database for AllDbs {
    async fn overview(&self) -> color_eyre::Result<responses::Overview> {
        match self {
            AllDbs::Sqlite(x) => x.overview().await,
            AllDbs::Libsql(x) => x.overview().await,
            AllDbs::Postgres(x) => x.overview().await,
            AllDbs::Mysql(x) => x.overview().await,
            AllDbs::Duckdb(x) => x.overview().await,
            AllDbs::Parquet(x) => x.overview().await,
            AllDbs::Csv(x) => x.overview().await,
            AllDbs::Clickhouse(x) => x.overview().await,
            AllDbs::MsSql(x) => x.overview().await,
        }
    }

    async fn tables(&self) -> color_eyre::Result<responses::Tables> {
        match self {
            AllDbs::Sqlite(x) => x.tables().await,
            AllDbs::Libsql(x) => x.tables().await,
            AllDbs::Postgres(x) => x.tables().await,
            AllDbs::Mysql(x) => x.tables().await,
            AllDbs::Duckdb(x) => x.tables().await,
            AllDbs::Parquet(x) => x.tables().await,
            AllDbs::Csv(x) => x.tables().await,
            AllDbs::Clickhouse(x) => x.tables().await,
            AllDbs::MsSql(x) => x.tables().await,
        }
    }

    async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
        match self {
            AllDbs::Sqlite(x) => x.table(name).await,
            AllDbs::Libsql(x) => x.table(name).await,
            AllDbs::Postgres(x) => x.table(name).await,
            AllDbs::Mysql(x) => x.table(name).await,
            AllDbs::Duckdb(x) => x.table(name).await,
            AllDbs::Parquet(x) => x.table(name).await,
            AllDbs::Csv(x) => x.table(name).await,
            AllDbs::Clickhouse(x) => x.table(name).await,
            AllDbs::MsSql(x) => x.table(name).await,
        }
    }

    async fn table_data(
        &self,
        name: String,
        page: i32,
    ) -> color_eyre::Result<responses::TableData> {
        match self {
            AllDbs::Sqlite(x) => x.table_data(name, page).await,
            AllDbs::Libsql(x) => x.table_data(name, page).await,
            AllDbs::Postgres(x) => x.table_data(name, page).await,
            AllDbs::Mysql(x) => x.table_data(name, page).await,
            AllDbs::Duckdb(x) => x.table_data(name, page).await,
            AllDbs::Parquet(x) => x.table_data(name, page).await,
            AllDbs::Csv(x) => x.table_data(name, page).await,
            AllDbs::Clickhouse(x) => x.table_data(name, page).await,
            AllDbs::MsSql(x) => x.table_data(name, page).await,
        }
    }

    async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
        match self {
            AllDbs::Sqlite(x) => x.tables_with_columns().await,
            AllDbs::Libsql(x) => x.tables_with_columns().await,
            AllDbs::Postgres(x) => x.tables_with_columns().await,
            AllDbs::Mysql(x) => x.tables_with_columns().await,
            AllDbs::Duckdb(x) => x.tables_with_columns().await,
            AllDbs::Parquet(x) => x.tables_with_columns().await,
            AllDbs::Csv(x) => x.tables_with_columns().await,
            AllDbs::Clickhouse(x) => x.tables_with_columns().await,
            AllDbs::MsSql(x) => x.tables_with_columns().await,
        }
    }

    async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
        match self {
            AllDbs::Sqlite(x) => x.query(query).await,
            AllDbs::Libsql(x) => x.query(query).await,
            AllDbs::Postgres(x) => x.query(query).await,
            AllDbs::Mysql(x) => x.query(query).await,
            AllDbs::Duckdb(x) => x.query(query).await,
            AllDbs::Parquet(x) => x.query(query).await,
            AllDbs::Csv(x) => x.query(query).await,
            AllDbs::Clickhouse(x) => x.query(query).await,
            AllDbs::MsSql(x) => x.query(query).await,
        }
    }

    async fn erd(&self) -> color_eyre::Result<responses::Erd> {
        match self {
            AllDbs::Sqlite(x) => x.erd().await,
            AllDbs::Libsql(x) => x.erd().await,
            AllDbs::Postgres(x) => x.erd().await,
            AllDbs::Mysql(x) => x.erd().await,
            AllDbs::Duckdb(x) => x.erd().await,
            AllDbs::Parquet(x) => x.erd().await,
            AllDbs::Csv(x) => x.erd().await,
            AllDbs::Clickhouse(x) => x.erd().await,
            AllDbs::MsSql(x) => x.erd().await,
        }
    }
}

mod sqlite {
    use color_eyre::eyre::OptionExt;
    use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};
    use tokio_rusqlite::{Connection, OpenFlags, rusqlite};

    use crate::{Database, ROWS_PER_PAGE, SAMPLE_DB, helpers, responses};

    #[derive(Clone)]
    pub struct Db {
        path: String,
        conn: Arc<Connection>,
        query_timeout: Duration,
    }

    impl Db {
        pub async fn open(path: String, query_timeout: Duration) -> color_eyre::Result<Self> {
            let conn = if path == "preview" {
                tokio::fs::write("sample.db", SAMPLE_DB).await?;
                Connection::open_with_flags("sample.db", OpenFlags::SQLITE_OPEN_READ_ONLY).await?
            } else {
                Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).await?
            };

            let db = Self {
                path: if path == "preview" {
                    "sample.db".to_owned()
                } else {
                    path
                },
                query_timeout,
                conn: Arc::new(conn),
            };

            // This is meant to test if the file at path is actually a DB.
            let tables = db
                .call(|conn| {
                    conn.query_row(
                        &sql!(
                            r#"
                            SELECT count(*) FROM sqlite_master
                            WHERE type="table"
                            "#
                        ),
                        (),
                        |r| r.get::<_, i32>(0),
                    )
                })
                .await?;

            tracing::info!("found {tables} tables in {}", db.path);
            Ok(db)
        }

        async fn call<F, R>(&self, function: F) -> Result<R, tokio_rusqlite::Error>
        where
            F: FnOnce(&mut rusqlite::Connection) -> rusqlite::Result<R> + Send + 'static,
            R: Send + 'static,
        {
            self.conn.call(function).await
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let file_name = Path::new(&self.path)
                .file_name()
                .ok_or_eyre("failed to get file name overview")?
                .to_str()
                .ok_or_eyre("file name is not utf-8")?
                .to_owned();

            let metadata = tokio::fs::metadata(&self.path).await?;

            let sqlite_version = tokio_rusqlite::version().to_owned();
            let db_size = helpers::format_size(metadata.len() as f64);
            let modified = Some(metadata.modified()?.into());
            let created = metadata.created().ok().map(Into::into);

            let (tables, indexes, triggers, views, row_counts, column_counts, index_counts) = self
                .call(move |conn| {
                    let tables = conn.query_row(
                        &sql!(
                            r#"
                            SELECT count(*) FROM sqlite_master
                            WHERE type="table"
                            "#
                        ),
                        (),
                        |r| r.get::<_, i32>(0),
                    )?;

                    let indexes = conn.query_row(
                        &sql!(
                            r#"
                            SELECT count(*) FROM sqlite_master
                            WHERE type="index"
                            "#
                        ),
                        (),
                        |r| r.get::<_, i32>(0),
                    )?;

                    let triggers = conn.query_row(
                        &sql!(
                            r#"
                            SELECT count(*) FROM sqlite_master
                            WHERE type="trigger"
                            "#
                        ),
                        (),
                        |r| r.get::<_, i32>(0),
                    )?;

                    let views = conn.query_row(
                        &sql!(
                            r#"
                            SELECT count(*) FROM sqlite_master
                            WHERE type="view"
                            "#
                        ),
                        (),
                        |r| r.get::<_, i32>(0),
                    )?;

                    let mut stmt =
                        conn.prepare(&sql!(r#"SELECT name FROM sqlite_master WHERE type="table""#))?;
                    let table_names = stmt.query_map([], |row| row.get::<_, String>(0))?;
                    let table_names = table_names.collect::<Result<Vec<_>, _>>()?;

                    let mut row_counts = HashMap::with_capacity(tables as usize);
                    for name in table_names.iter() {
                        let count = conn
                            .query_row(&sql!("SELECT count(*) FROM \"{name}\""), (), |r| {
                                r.get::<_, i32>(0)
                            })
                            .unwrap_or(0);

                        row_counts.insert(name.to_owned(), count);
                    }

                    let mut row_counts = row_counts
                        .into_iter()
                        .map(|(name, count)| responses::Count { name, count })
                        .collect::<Vec<_>>();

                    row_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

                    let mut column_counts = HashMap::with_capacity(tables as usize);
                    for name in table_names.iter() {
                        let count = conn
                            .prepare(&sql!("SELECT * FROM pragma_table_info(?1)"))
                            .and_then(|mut columns| {
                                Ok(columns.query_map([&name], |r| r.get::<_, String>(1))?.count()
                                    as i32)
                            })
                            .unwrap_or(0);

                        column_counts.insert(name.to_owned(), count);
                    }

                    let mut column_counts = column_counts
                        .into_iter()
                        .map(|(name, count)| responses::Count { name, count })
                        .collect::<Vec<_>>();

                    column_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

                    let mut index_counts = HashMap::with_capacity(tables as usize);
                    for name in table_names.iter() {
                        let count = conn
                            .query_row(
                                &sql!("SELECT count(*) FROM sqlite_master WHERE type='index' AND tbl_name=?1"),
                                [name],
                                |r| r.get::<_, i32>(0),
                            )
                            .unwrap_or(0);

                        let has_primary_key = conn
                            .query_row(&sql!("SELECT * FROM pragma_table_info(?1)"), [&name], |r| {
                                r.get::<_, i32>(5)
                            })
                            .map(|v| v == 1)
                            .unwrap_or(false);

                        let count = if has_primary_key { count + 1 } else { count };

                        index_counts.insert(name.to_owned(), count);
                    }

                    let mut index_counts = index_counts
                        .into_iter()
                        .map(|(name, count)| responses::Count { name, count })
                        .collect::<Vec<_>>();

                    index_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

                    Ok((
                        tables,
                        indexes,
                        triggers,
                        views,
                        row_counts,
                        column_counts,
                        index_counts,
                    ))
                })
                .await?;

            Ok(responses::Overview {
                file_name,
                sqlite_version: Some(sqlite_version),
                db_size,
                created,
                modified,
                tables,
                indexes,
                triggers,
                views,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let tables = self
                .call(move |conn| {
                    let mut stmt = conn.prepare(&sql!(
                        r#"SELECT name FROM sqlite_master WHERE type="table""#
                    ))?;
                    let table_names = stmt
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<Vec<_>>();

                    let mut table_counts = HashMap::with_capacity(table_names.len());
                    for name in table_names {
                        let name = name?;
                        let count = conn
                            .query_row(&sql!("SELECT count(*) FROM \"{name}\""), (), |r| {
                                r.get::<_, i32>(0)
                            })
                            .unwrap_or(0);

                        table_counts.insert(name, count);
                    }

                    let mut counts = table_counts
                        .into_iter()
                        .map(|(name, count)| responses::Count { name, count })
                        .collect::<Vec<_>>();

                    counts.sort_by(|a, b| a.count.cmp(&b.count).then(a.name.cmp(&b.name)));

                    let views = conn
                        .prepare(&sql!(
                            r#"SELECT name FROM sqlite_master WHERE type="view" ORDER BY name"#
                        ))?
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;

                    Ok(responses::Tables {
                        tables: counts,
                        views,
                    })
                })
                .await?;

            Ok(tables)
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let metadata = tokio::fs::metadata(&self.path).await?;
            let more_than_five = metadata.len() > 5_000_000_000;

            Ok(self
                .call(move |conn| {
                    let sql = conn.query_row(
                        &sql!(
                            r#"
                            SELECT sql FROM sqlite_master
                            WHERE type IN ('table', 'view') AND name = ?1
                            "#
                        ),
                        [&name],
                        |r| r.get::<_, String>(0),
                    )?;

                    let row_count = conn
                        .query_row(&sql!("SELECT count(*) FROM \"{name}\""), (), |r| {
                            r.get::<_, i32>(0)
                        })
                        .unwrap_or(0);

                    let table_size = if more_than_five {
                        "> 5GB".to_owned()
                    } else {
                        conn.query_row(
                            &sql!("SELECT SUM(pgsize) FROM dbstat WHERE name = ?1"),
                            [&name],
                            |r| r.get::<_, i64>(0),
                        )
                        .map(|size| helpers::format_size(size as f64))
                        .unwrap_or_else(|_| "N/A".to_owned())
                    };

                    let index_count = conn
                        .query_row(
                            &sql!("SELECT count(*) FROM sqlite_master WHERE type='index' AND tbl_name=?1"),
                            [&name],
                            |r| r.get::<_, i32>(0),
                        )
                        .unwrap_or(0);

                    let has_primary_key = conn
                        .query_row(&sql!("SELECT * FROM pragma_table_info(?1)"), [&name], |r| {
                            r.get::<_, i32>(5)
                        })
                        .map(|v| v == 1)
                        .unwrap_or(false);
                    let index_count = if has_primary_key {
                        index_count + 1
                    } else {
                        index_count
                    };

                    let column_count = conn
                        .prepare(&sql!("SELECT * FROM pragma_table_info(?1)"))
                        .and_then(|mut columns| {
                            Ok(columns
                                .query_map([&name], |r| r.get::<_, String>(1))?
                                .count() as i32)
                        })
                        .unwrap_or(0);

                    Ok(responses::Table {
                        name,
                        sql: Some(sql),
                        row_count,
                        table_size,
                        index_count,
                        column_count,
                    })
                })
                .await?)
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            Ok(self
                .call(move |conn| {
                    let first_column = conn.query_row(
                        &sql!("SELECT * FROM pragma_table_info(?1)"),
                        [&name],
                        |r| r.get::<_, String>(1),
                    )?;

                    let offset = (page - 1) * ROWS_PER_PAGE;
                    let mut stmt = conn.prepare(&sql!(
                        r#"
                        SELECT *
                        FROM "{name}"
                        ORDER BY "{first_column}"
                        LIMIT {ROWS_PER_PAGE}
                        OFFSET {offset}
                        "#
                    ))?;
                    let columns = stmt
                        .column_names()
                        .map(ToOwned::to_owned)
                        .collect::<Vec<_>>();

                    let columns_len = columns.len();
                    let rows = stmt
                        .query_map((), |r| {
                            let mut rows = Vec::with_capacity(columns_len);
                            for i in 0..columns_len {
                                let val = helpers::rusqlite_value_to_json(r.get_ref(i)?);
                                rows.push(val);
                            }
                            Ok(rows)
                        })?
                        .filter_map(|x| x.ok())
                        .collect::<Vec<_>>();

                    Ok(responses::TableData { columns, rows })
                })
                .await?)
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            Ok(self
                .call(move |conn| {
                    let mut stmt = conn.prepare(&sql!(
                        r#"SELECT name FROM sqlite_master WHERE type="table""#
                    ))?;
                    let table_names = stmt
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<Vec<_>>();

                    let mut tables = Vec::with_capacity(table_names.len());
                    for name in table_names {
                        let table_name = name?;

                        let columns = conn
                            .prepare(&sql!("SELECT * FROM pragma_table_info(?1)"))
                            .and_then(|mut columns| {
                                Ok(columns
                                    .query_map([&table_name], |r| r.get::<_, String>(1))?
                                    .filter_map(|res| res.ok())
                                    .collect::<Vec<_>>())
                            })
                            .unwrap_or_default();

                        tables.push(responses::TableWithColumns {
                            table_name,
                            columns,
                        });
                    }

                    tables.sort_by_key(|t| t.table_name.len());

                    Ok(responses::TablesWithColumns { tables })
                })
                .await?)
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let res = self.call(move |conn| {
                let mut stmt = conn.prepare(&query)?;
                let columns = stmt
                    .column_names()
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>();

                let columns_len = columns.len();
                let rows: Result<Vec<_>, _> = stmt
                    .query_map((), |r| {
                        let mut rows = Vec::with_capacity(columns_len);
                        for i in 0..columns_len {
                            let val = helpers::rusqlite_value_to_json(r.get_ref(i)?);
                            rows.push(val);
                        }
                        Ok(rows)
                    })?
                    .collect();
                let rows = rows?;

                Ok(responses::Query { columns, rows })
            });

            let res = tokio::time::timeout(self.query_timeout, res).await??;

            Ok(res)
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            Ok(self
                .call(move |conn| {
                    // Get all table names
                    let mut stmt = conn.prepare(&sql!(
                        r#"SELECT name FROM sqlite_master WHERE type="table""#
                    ))?;
                    let table_names = stmt
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;

                    let mut tables = Vec::with_capacity(table_names.len());
                    let mut relationships = Vec::new();

                    for table_name in table_names {
                        // Get column info: cid, name, type, notnull, dflt_value, pk
                        let mut col_stmt =
                            conn.prepare(&sql!("SELECT * FROM pragma_table_info(?1)"))?;
                        let columns = col_stmt
                            .query_map([&table_name], |r| {
                                Ok(responses::ErdColumn {
                                    name: r.get::<_, String>(1)?,
                                    data_type: r.get::<_, String>(2)?,
                                    nullable: r.get::<_, i32>(3)? == 0,
                                    is_primary_key: r.get::<_, i32>(5)? > 0,
                                })
                            })?
                            .collect::<Result<Vec<_>, _>>()?;

                        // Get foreign keys: id, seq, table, from, to, on_update, on_delete, match
                        let mut fk_stmt =
                            conn.prepare(&sql!("SELECT * FROM pragma_foreign_key_list(?1)"))?;
                        let fks = fk_stmt
                            .query_map([&table_name], |r| {
                                Ok(responses::ErdRelationship {
                                    from_table: table_name.clone(),
                                    from_column: r.get::<_, String>(3)?,
                                    to_table: r.get::<_, String>(2)?,
                                    to_column: r.get::<_, String>(4)?,
                                })
                            })?
                            .collect::<Result<Vec<_>, _>>()?;

                        relationships.extend(fks);
                        tables.push(responses::ErdTable {
                            name: table_name,
                            columns,
                        });
                    }

                    Ok(responses::Erd {
                        tables,
                        relationships,
                    })
                })
                .await?)
        }
    }
}

mod libsql {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use color_eyre::eyre::OptionExt;
    use futures::TryStreamExt;
    use libsql::Builder;

    use crate::{Database, ROWS_PER_PAGE, helpers, responses};

    #[derive(Clone)]
    pub struct Db {
        name: String,
        db: Arc<libsql::Database>,
        query_timeout: Duration,
    }

    fn is_remote(database: &str) -> bool {
        ["libsql://", "http://", "https://", "ws://", "wss://"]
            .iter()
            .any(|scheme| database.starts_with(scheme))
    }

    impl Db {
        pub async fn open(
            database: String,
            auth_token: Option<String>,
            query_timeout: Duration,
        ) -> color_eyre::Result<Self> {
            let db = if is_remote(&database) {
                Builder::new_remote(database.clone(), auth_token.unwrap_or_default())
                    .build()
                    .await?
            } else {
                Builder::new_local(&database).build().await?
            };
            let conn = db.connect()?;

            let tables = conn
                .query(
                    &sql!(
                        r#"
                        SELECT count(*) FROM sqlite_master
                        WHERE type="table"
                        "#
                    ),
                    (),
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(0)?;

            tracing::info!(
                "found {tables} table{} in {database}",
                if tables == 1 { "" } else { "s" }
            );

            Ok(Self {
                name: database,
                query_timeout,
                db: Arc::new(db),
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let file_name = self.name.to_owned();

            let conn = self.db.connect()?;

            let sqlite_version = conn
                .query(&sql!("SELECT sqlite_version();"), ())
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<String>(0)?;

            let page_count = conn
                .query(&sql!("PRAGMA page_count;"), ())
                .await?
                .next()
                .await?
                .ok_or_eyre("could not get page count")?
                .get::<u64>(0)?;
            let page_size = conn
                .query(&sql!("PRAGMA page_size;"), ())
                .await?
                .next()
                .await?
                .ok_or_eyre("could not get page size")?
                .get::<u64>(0)?;

            let db_size = helpers::format_size((page_count * page_size) as f64);
            let modified = None;
            let created = None;

            let tables = conn
                .query(
                    &sql!(
                        r#"
                        SELECT count(*) FROM sqlite_master
                        WHERE type="table"
                        "#
                    ),
                    (),
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(0)?;

            let indexes = conn
                .query(
                    &sql!(
                        r#"
                        SELECT count(*) FROM sqlite_master
                        WHERE type="index"
                        "#
                    ),
                    (),
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(0)?;

            let triggers = conn
                .query(
                    &sql!(
                        r#"
                        SELECT count(*) FROM sqlite_master
                        WHERE type="trigger"
                        "#
                    ),
                    (),
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(0)?;

            let views = conn
                .query(
                    &sql!(
                        r#"
                        SELECT count(*) FROM sqlite_master
                        WHERE type="view"
                        "#
                    ),
                    (),
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(0)?;

            let table_names = conn
                .query(
                    &sql!(r#"SELECT name FROM sqlite_master WHERE type="table""#),
                    (),
                )
                .await?
                .into_stream()
                .map_ok(|r| r.get::<String>(0))
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            let mut row_counts = HashMap::with_capacity(table_names.len());
            for name in table_names.iter() {
                let count = conn
                    .query(&sql!("SELECT count(*) FROM \"{name}\""), ())
                    .await?
                    .next()
                    .await?
                    .ok_or_eyre("no row returned from db")?
                    .get::<i32>(0)?;

                row_counts.insert(name.to_owned(), count);
            }

            let mut row_counts = row_counts
                .into_iter()
                .map(|(name, count)| responses::Count { name, count })
                .collect::<Vec<_>>();

            row_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut column_counts = HashMap::with_capacity(table_names.len());
            for name in table_names.iter() {
                let count = conn
                    .query(
                        &sql!("SELECT * FROM pragma_table_info(?1)"),
                        [name.to_owned()],
                    )
                    .await?
                    .into_stream()
                    .map_ok(|r| r.get::<String>(1))
                    .try_collect::<Vec<_>>()
                    .await?
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()?
                    .len() as i32;

                column_counts.insert(name.to_owned(), count);
            }

            let mut column_counts = column_counts
                .into_iter()
                .map(|(name, count)| responses::Count { name, count })
                .collect::<Vec<_>>();

            column_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut index_counts = HashMap::with_capacity(table_names.len());
            for name in table_names.iter() {
                let index_count = conn
                    .query(
                        &sql!(
                            "SELECT count(*) FROM sqlite_master WHERE type='index' AND tbl_name=?1"
                        ),
                        [name.to_owned()],
                    )
                    .await?
                    .next()
                    .await?
                    .ok_or_eyre("no row returned from db")?
                    .get::<i32>(0)?;

                let has_primary_key = conn
                    .query(
                        &sql!("SELECT * FROM pragma_table_info(?1)"),
                        [name.to_owned()],
                    )
                    .await?
                    .next()
                    .await?
                    .ok_or_eyre("no row returned from db")?
                    .get::<i32>(5)?
                    == 1;

                let index_count = if has_primary_key {
                    index_count + 1
                } else {
                    index_count
                };

                index_counts.insert(name.to_owned(), index_count);
            }

            let mut index_counts = index_counts
                .into_iter()
                .map(|(name, count)| responses::Count { name, count })
                .collect::<Vec<_>>();

            index_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            Ok(responses::Overview {
                file_name,
                sqlite_version: Some(sqlite_version),
                db_size,
                created,
                modified,
                tables,
                indexes,
                triggers,
                views,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let conn = self.db.connect()?;

            let table_names = conn
                .query(
                    &sql!(r#"SELECT name FROM sqlite_master WHERE type="table""#),
                    (),
                )
                .await?
                .into_stream()
                .map_ok(|r| r.get::<String>(0))
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            let mut table_counts = HashMap::with_capacity(table_names.len());
            for name in table_names {
                let count = conn
                    .query(&sql!("SELECT count(*) FROM \"{name}\""), ())
                    .await?
                    .next()
                    .await?
                    .ok_or_eyre("no row returned from db")?
                    .get::<i32>(0)?;

                table_counts.insert(name, count);
            }

            let mut tables = table_counts
                .into_iter()
                .map(|(name, count)| responses::Count { name, count })
                .collect::<Vec<_>>();

            tables.sort_by_key(|r| r.count);

            let views = conn
                .query(
                    &sql!(r#"SELECT name FROM sqlite_master WHERE type="view" ORDER BY name"#),
                    (),
                )
                .await?
                .into_stream()
                .map_ok(|r| r.get::<String>(0))
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            Ok(responses::Tables { tables, views })
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let conn = self.db.connect()?;

            let sql = conn
                .query(
                    &sql!(
                        r#"
                        SELECT sql FROM sqlite_master
                        WHERE type IN ('table', 'view') AND name = ?1
                        "#
                    ),
                    [name.to_owned()],
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<String>(0)?;

            let row_count = conn
                .query(&sql!("SELECT count(*) FROM \"{name}\""), ())
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(0)?;

            let table_size = conn
                .query(
                    &sql!("SELECT coalesce(SUM(pgsize), 0) FROM dbstat WHERE name = ?1"),
                    [name.to_owned()],
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i64>(0)?;
            let table_size = helpers::format_size(table_size as f64);

            let index_count = conn
                .query(
                    &sql!("SELECT count(*) FROM sqlite_master WHERE type='index' AND tbl_name=?1"),
                    [name.to_owned()],
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(0)?;

            let has_primary_key = conn
                .query(
                    &sql!("SELECT * FROM pragma_table_info(?1)"),
                    [name.to_owned()],
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<i32>(5)?
                == 1;

            let index_count = if has_primary_key {
                index_count + 1
            } else {
                index_count
            };

            let column_count = conn
                .query(
                    &sql!("SELECT * FROM pragma_table_info(?1)"),
                    [name.to_owned()],
                )
                .await?
                .into_stream()
                .map_ok(|r| r.get::<String>(1))
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?
                .len() as i32;

            Ok(responses::Table {
                name,
                sql: Some(sql),
                row_count,
                table_size,
                index_count,
                column_count,
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let conn = self.db.connect()?;

            let first_column = conn
                .query(
                    &sql!("SELECT * FROM pragma_table_info(?1)"),
                    [name.to_owned()],
                )
                .await?
                .next()
                .await?
                .ok_or_eyre("no row returned from db")?
                .get::<String>(1)?;

            let columns = conn
                .query(
                    &sql!("SELECT * FROM pragma_table_info(?1)"),
                    [name.to_owned()],
                )
                .await?
                .into_stream()
                .map_ok(|r| r.get::<String>(1))
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            let columns_len = columns.len();
            let offset = (page - 1) * ROWS_PER_PAGE;
            let rows = conn
                .query(
                    &sql!(
                        r#"
                        SELECT *
                        FROM "{name}"
                        ORDER BY "{first_column}"
                        LIMIT {ROWS_PER_PAGE}
                        OFFSET {offset}
                        "#,
                    ),
                    (),
                )
                .await?
                .into_stream()
                .map_ok(|r| {
                    let mut rows = Vec::with_capacity(columns_len);
                    for i in 0..columns_len {
                        let val = helpers::libsql_value_to_json(r.get_value(i as i32)?);
                        rows.push(val);
                    }
                    color_eyre::eyre::Ok(rows)
                })
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let conn = self.db.connect()?;

            let table_names = conn
                .query(
                    &sql!(r#"SELECT name FROM sqlite_master WHERE type="table""#),
                    (),
                )
                .await?
                .into_stream()
                .map_ok(|r| r.get::<String>(0))
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            let mut tables = Vec::with_capacity(table_names.len());
            for table_name in table_names {
                let columns = conn
                    .query(
                        &sql!("SELECT * FROM pragma_table_info(?1)"),
                        [table_name.to_owned()],
                    )
                    .await?
                    .into_stream()
                    .map_ok(|r| r.get::<String>(1))
                    .try_collect::<Vec<_>>()
                    .await?
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()?;

                tables.push(responses::TableWithColumns {
                    table_name,
                    columns,
                });
            }

            tables.sort_by_key(|t| t.table_name.len());

            Ok(responses::TablesWithColumns { tables })
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let conn = self.db.connect()?;
            let stmt = conn.prepare(&query).await?;
            let rows = stmt.query(()).await?;

            let columns = (0..rows.column_count())
                .map(|i| rows.column_name(i).unwrap_or_default().to_owned())
                .collect::<Vec<_>>();
            let columns_len = columns.len();

            let rows = rows
                .into_stream()
                .map_ok(|r| {
                    (0..columns_len)
                        .map(|i| Ok(helpers::libsql_value_to_json(r.get_value(i as i32)?)))
                        .collect::<color_eyre::Result<Vec<_>>>()
                })
                .try_collect::<Vec<_>>();

            let rows = tokio::time::timeout(self.query_timeout, rows)
                .await??
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            let conn = self.db.connect()?;

            // Get all table names
            let table_names = conn
                .query(
                    &sql!(r#"SELECT name FROM sqlite_master WHERE type="table""#),
                    (),
                )
                .await?
                .into_stream()
                .map_ok(|r| r.get::<String>(0))
                .try_collect::<Vec<_>>()
                .await?
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;

            let mut tables = Vec::with_capacity(table_names.len());
            let mut relationships = Vec::new();

            for table_name in table_names {
                // Get column info: cid, name, type, notnull, dflt_value, pk
                let columns = conn
                    .query(
                        &sql!("SELECT * FROM pragma_table_info(?1)"),
                        [table_name.to_owned()],
                    )
                    .await?
                    .into_stream()
                    .map_ok(|r| {
                        color_eyre::eyre::Ok(responses::ErdColumn {
                            name: r.get::<String>(1)?,
                            data_type: r.get::<String>(2)?,
                            nullable: r.get::<i32>(3)? == 0,
                            is_primary_key: r.get::<i32>(5)? > 0,
                        })
                    })
                    .try_collect::<Vec<_>>()
                    .await?
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()?;

                // Get foreign keys: id, seq, table, from, to, on_update, on_delete, match
                let fks = conn
                    .query(
                        &sql!("SELECT * FROM pragma_foreign_key_list(?1)"),
                        [table_name.to_owned()],
                    )
                    .await?
                    .into_stream()
                    .map_ok(|r| {
                        let tn = table_name.clone();
                        color_eyre::eyre::Ok(responses::ErdRelationship {
                            from_table: tn,
                            from_column: r.get::<String>(3)?,
                            to_table: r.get::<String>(2)?,
                            to_column: r.get::<String>(4)?,
                        })
                    })
                    .try_collect::<Vec<_>>()
                    .await?
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()?;

                relationships.extend(fks);
                tables.push(responses::ErdTable {
                    name: table_name,
                    columns,
                });
            }

            Ok(responses::Erd {
                tables,
                relationships,
            })
        }
    }
}

mod postgres {
    use std::{sync::Arc, time::Duration};

    use tokio_postgres::Client;

    use crate::{
        Database, ROWS_PER_PAGE, helpers,
        responses::{self, Count},
    };

    #[derive(Clone)]
    pub struct Db {
        client: Arc<Client>,
        schema: String,
        query_timeout: Duration,
    }

    fn parse_config(url: &str) -> Result<tokio_postgres::Config, tokio_postgres::Error> {
        let mut config = url.parse::<tokio_postgres::Config>()?;
        if config.get_hosts().is_empty() {
            #[cfg(unix)]
            {
                config.host_path("/var/run/postgresql");
                config.host_path("/tmp");
            }
            config.host("localhost");
        }
        Ok(config)
    }

    impl Db {
        pub async fn open(
            url: String,
            schema: String,
            query_timeout: Duration,
        ) -> color_eyre::Result<Self> {
            let mut root_store = rustls::RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let tls_config = rustls::ClientConfig::builder()
                .with_root_certificates(root_store)
                .with_no_client_auth();
            let connector = tokio_postgres_rustls::MakeRustlsConnect::new(tls_config);

            let (client, connection) = parse_config(&url)?.connect(connector).await?;

            // The connection object performs the actual communication with the database,
            // so spawn it off to run on its own.
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    eprintln!("postgres connection error: {e}");
                }
            });

            let tables: i64 = client
                .query_one(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM information_schema.tables
                        WHERE table_schema = $1
                        AND table_type = 'BASE TABLE'
                        "#
                    ),
                    &[&schema],
                )
                .await?
                .get(0);

            tracing::info!(
                "found {tables} table{} in {url}",
                if tables == 1 { "" } else { "s" }
            );

            Ok(Self {
                schema,
                query_timeout,
                client: Arc::new(client),
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let schema = &self.schema;

            let file_name: String = self
                .client
                .query_one(&sql!("SELECT current_database()"), &[])
                .await?
                .get(0);

            let db_size: i64 = self
                .client
                .query_one(&sql!("SELECT pg_database_size($1)"), &[&file_name])
                .await?
                .get(0);
            let db_size = helpers::format_size(db_size as f64);

            let modified = None;
            let created = None;

            let tables: i64 = self
                .client
                .query_one(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM information_schema.tables
                        WHERE table_schema = $1
                        AND table_type = 'BASE TABLE'
                        "#
                    ),
                    &[schema],
                )
                .await?
                .get(0);

            let indexes: i64 = self
                .client
                .query_one(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM pg_indexes
                        WHERE schemaname = $1
                        "#
                    ),
                    &[schema],
                )
                .await?
                .get(0);

            let triggers: i64 = self
                .client
                .query_one(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM information_schema.triggers
                        WHERE trigger_schema = $1
                        "#
                    ),
                    &[schema],
                )
                .await?
                .get(0);

            let views: i64 = self
                .client
                .query_one(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM information_schema.views
                        WHERE table_schema = $1;
                        "#
                    ),
                    &[schema],
                )
                .await?
                .get(0);

            let mut row_counts = self
                .client
                .query(
                    &sql!(
                        r#"
                        SELECT table_name
                        FROM information_schema.tables
                        WHERE table_schema = $1
                        "#
                    ),
                    &[schema],
                )
                .await?
                .into_iter()
                .map(|r| Count {
                    name: r.get(0),
                    count: 0,
                })
                .collect::<Vec<_>>();

            for table in row_counts.iter_mut() {
                let count: i64 = self
                    .client
                    .query_one(&sql!(r#"SELECT count(*) FROM "{}""#, table.name), &[])
                    .await?
                    .get(0);
                table.count = count as i32;
            }

            row_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut column_counts = self
                .client
                .query(
                    &sql!(
                        r#"
                        SELECT table_name
                        FROM information_schema.tables
                        WHERE table_schema = $1
                        "#
                    ),
                    &[schema],
                )
                .await?
                .into_iter()
                .map(|r| Count {
                    name: r.get(0),
                    count: 0,
                })
                .collect::<Vec<_>>();

            for table in column_counts.iter_mut() {
                let count: i64 = self
                    .client
                    .query_one(
                        &sql!(
                            r#"
                            SELECT count(*)
                            FROM information_schema.columns
                            WHERE table_schema = $1
                            AND table_name = $2
                            "#
                        ),
                        &[schema, &table.name],
                    )
                    .await?
                    .get(0);

                table.count = count as i32;
            }

            column_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut index_counts = self
                .client
                .query(
                    &sql!(
                        r#"
                        SELECT table_name
                        FROM information_schema.tables
                        WHERE table_schema = $1
                        "#
                    ),
                    &[schema],
                )
                .await?
                .into_iter()
                .map(|r| Count {
                    name: r.get(0),
                    count: 0,
                })
                .collect::<Vec<_>>();

            for table in index_counts.iter_mut() {
                let count: i64 = self
                    .client
                    .query_one(
                        &sql!(
                            r#"
                            SELECT count(*)
                            FROM pg_indexes
                            WHERE schemaname = $1
                            AND tablename = $2
                            "#
                        ),
                        &[schema, &table.name],
                    )
                    .await?
                    .get(0);

                table.count = count as i32;
            }

            index_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            Ok(responses::Overview {
                file_name,
                sqlite_version: None,
                db_size,
                created,
                modified,
                tables: tables as i32,
                indexes: indexes as i32,
                triggers: triggers as i32,
                views: views as i32,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let schema = &self.schema;

            let mut tables = Vec::new();
            let mut views = Vec::new();
            for row in self
                .client
                .query(
                    &sql!(
                        r#"
                        SELECT table_name, table_type = 'VIEW'
                        FROM information_schema.tables
                        WHERE table_schema = $1
                        ORDER BY table_name
                        "#
                    ),
                    &[schema],
                )
                .await?
            {
                if row.get(1) {
                    views.push(row.get(0));
                } else {
                    tables.push(Count {
                        name: row.get(0),
                        count: 0,
                    });
                }
            }

            for table in tables.iter_mut() {
                let count: i64 = self
                    .client
                    .query_one(&sql!(r#"SELECT count(*) FROM "{}""#, table.name), &[])
                    .await?
                    .get(0);
                table.count = count as i32;
            }

            tables.sort_by_key(|r| r.count);

            Ok(responses::Tables { tables, views })
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let schema = &self.schema;

            let row_count: i64 = self
                .client
                .query_one(&sql!(r#"SELECT count(*) FROM "{name}""#), &[])
                .await?
                .get(0);

            let table_size: i64 = self
                .client
                .query_one(
                    &sql!("SELECT pg_total_relation_size(format('%I.%I', $1::text, $2::text)::regclass)"),
                    &[schema, &name],
                )
                .await?
                .get(0);
            let table_size = helpers::format_size(table_size as f64);

            let index_count: i64 = self
                .client
                .query_one(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM pg_indexes
                        WHERE schemaname = $1
                        AND tablename = $2
                        "#
                    ),
                    &[schema, &name],
                )
                .await?
                .get(0);

            let column_count: i64 = self
                .client
                .query_one(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM information_schema.columns
                        WHERE table_schema = $1
                        AND table_name = $2
                        "#
                    ),
                    &[schema, &name],
                )
                .await?
                .get(0);

            Ok(responses::Table {
                name,
                sql: None,
                row_count: row_count as i32,
                table_size,
                index_count: index_count as i32,
                column_count: column_count as i32,
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let schema = &self.schema;

            let first_column: String = self
                .client
                .query_one(
                    &sql!(
                        r#"
                        SELECT column_name
                        FROM information_schema.columns
                        WHERE table_schema = $1
                        AND table_name = $2
                        ORDER BY ordinal_position
                        LIMIT 1
                        "#
                    ),
                    &[schema, &name],
                )
                .await?
                .get(0);

            let offset = (page - 1) * ROWS_PER_PAGE;
            let sql = sql!(
                r#"
                SELECT * FROM "{name}"
                ORDER BY "{first_column}"
                LIMIT {ROWS_PER_PAGE}
                OFFSET {offset}
                "#
            );

            let stmt = self.client.prepare(&sql).await?;
            let columns = stmt
                .columns()
                .iter()
                .map(|c| c.name().to_owned())
                .collect::<Vec<_>>();

            let columns_len = columns.len();
            let rows = self
                .client
                .simple_query(&sql)
                .await?
                .into_iter()
                .filter_map(|r| {
                    if let tokio_postgres::SimpleQueryMessage::Row(row) = r {
                        Some(row)
                    } else {
                        None
                    }
                })
                .map(|r| {
                    let mut rows = Vec::with_capacity(columns_len);
                    for i in 0..columns_len {
                        let val = r.get(i).unwrap_or_default();
                        let val = serde_json::Value::String(val.to_owned());
                        rows.push(val);
                    }
                    rows
                })
                .collect::<Vec<_>>();

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let schema = &self.schema;

            let table_names = self
                .client
                .query(
                    &sql!(
                        r#"
                        SELECT table_name
                        FROM information_schema.tables
                        WHERE table_schema = $1
                        "#
                    ),
                    &[schema],
                )
                .await?
                .into_iter()
                .map(|r| r.get(0))
                .collect::<Vec<String>>();

            let mut tables = Vec::with_capacity(table_names.len());
            for table_name in table_names {
                let columns = self
                    .client
                    .query(
                        &sql!(
                            r#"
                            SELECT column_name
                            FROM information_schema.columns
                            WHERE table_schema = $1
                            AND table_name = $2
                            "#
                        ),
                        &[schema, &table_name],
                    )
                    .await?
                    .into_iter()
                    .map(|r| r.get(0))
                    .collect::<Vec<String>>();

                tables.push(responses::TableWithColumns {
                    table_name,
                    columns,
                });
            }

            tables.sort_by_key(|t| t.table_name.len());

            Ok(responses::TablesWithColumns { tables })
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let stmt = self.client.prepare(&query).await?;
            let columns = stmt
                .columns()
                .iter()
                .map(|c| c.name().to_owned())
                .collect::<Vec<_>>();

            let columns_len = columns.len();
            let rows = self.client.simple_query(&query);
            let rows = tokio::time::timeout(self.query_timeout, rows)
                .await??
                .into_iter()
                .filter_map(|r| {
                    if let tokio_postgres::SimpleQueryMessage::Row(row) = r {
                        Some(row)
                    } else {
                        None
                    }
                })
                .map(|r| {
                    let mut rows = Vec::with_capacity(columns_len);
                    for i in 0..columns_len {
                        let val = r.get(i).unwrap_or_default();
                        let val = serde_json::Value::String(val.to_owned());
                        rows.push(val);
                    }
                    rows
                })
                .collect::<Vec<_>>();

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            let schema = &self.schema;

            // Get all tables with columns
            let columns_query = &sql!(
                r#"
                SELECT
                    c.table_name,
                    c.column_name,
                    c.data_type,
                    c.is_nullable,
                    CASE WHEN kcu.column_name IS NOT NULL THEN true ELSE false END as is_primary_key
                FROM information_schema.columns c
                LEFT JOIN information_schema.table_constraints tc
                    ON c.table_schema = tc.table_schema
                    AND c.table_name = tc.table_name
                    AND tc.constraint_type = 'PRIMARY KEY'
                LEFT JOIN information_schema.key_column_usage kcu
                    ON tc.constraint_name = kcu.constraint_name
                    AND tc.table_schema = kcu.table_schema
                    AND c.column_name = kcu.column_name
                    AND c.table_name = kcu.table_name
                WHERE c.table_schema = $1
                ORDER BY c.table_name, c.ordinal_position
                "#
            );

            let column_rows = self.client.query(columns_query, &[schema]).await?;

            let mut table_map: std::collections::HashMap<String, Vec<responses::ErdColumn>> =
                std::collections::HashMap::new();

            for row in column_rows {
                let table_name: String = row.get(0);
                let column = responses::ErdColumn {
                    name: row.get(1),
                    data_type: row.get(2),
                    nullable: row.get::<_, String>(3) == "YES",
                    is_primary_key: row.get(4),
                };
                table_map.entry(table_name).or_default().push(column);
            }

            let tables: Vec<responses::ErdTable> = table_map
                .into_iter()
                .map(|(name, columns)| responses::ErdTable { name, columns })
                .collect();

            // Get foreign key relationships
            let fk_query = &sql!(
                r#"
                SELECT
                    kcu.table_name as from_table,
                    kcu.column_name as from_column,
                    ccu.table_name as to_table,
                    ccu.column_name as to_column
                FROM information_schema.table_constraints tc
                JOIN information_schema.key_column_usage kcu
                    ON tc.constraint_name = kcu.constraint_name
                    AND tc.table_schema = kcu.table_schema
                JOIN information_schema.constraint_column_usage ccu
                    ON ccu.constraint_name = tc.constraint_name
                    AND ccu.table_schema = tc.table_schema
                WHERE tc.constraint_type = 'FOREIGN KEY'
                AND tc.table_schema = $1
                "#
            );

            let fk_rows = self.client.query(fk_query, &[schema]).await?;
            let relationships: Vec<responses::ErdRelationship> = fk_rows
                .into_iter()
                .map(|row| responses::ErdRelationship {
                    from_table: row.get(0),
                    from_column: row.get(1),
                    to_table: row.get(2),
                    to_column: row.get(3),
                })
                .collect();

            Ok(responses::Erd {
                tables,
                relationships,
            })
        }
    }
}

mod mysql {
    use std::time::Duration;

    use color_eyre::eyre::OptionExt;
    use mysql_async::{Pool, prelude::*};

    use crate::{
        Database, ROWS_PER_PAGE, helpers,
        responses::{self, Count},
    };

    #[derive(Clone)]
    pub struct Db {
        pool: Pool,
        query_timeout: Duration,
    }

    fn quote_ident(name: &str) -> String {
        format!("`{}`", name.replace('`', "``"))
    }

    impl Db {
        pub async fn open(url: String, query_timeout: Duration) -> color_eyre::Result<Self> {
            let pool = Pool::from_url(&url)?;
            let conn = pool.get_conn().await?;

            let tables = sql!(
                r#"
                SELECT count(*) as count
                FROM information_schema.tables
                WHERE table_schema = DATABASE()
                AND table_type = 'BASE TABLE'
                "#
            )
            .with(())
            .first(conn)
            .await?
            .map(|count: i32| count)
            .ok_or_eyre("couldn't count tables")?;

            tracing::info!(
                "found {tables} table{} in {url}",
                if tables == 1 { "" } else { "s" }
            );

            Ok(Self {
                pool,
                query_timeout,
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let mut conn = self.pool.get_conn().await?;

            let file_name = sql!("SELECT database() AS name")
                .with(())
                .first(&mut conn)
                .await?
                .map(|name: String| name)
                .ok_or_eyre("couldn't get database name")?;

            let db_size = sql!(
                r#"
                SELECT coalesce(sum(data_length + index_length), 0) AS size
                FROM information_schema.tables
                WHERE table_schema = database()
                "#
            )
            .with(())
            .first(&mut conn)
            .await?
            .map(|size: i64| size)
            .ok_or_eyre("couldn't get database size")?;
            let db_size = helpers::format_size(db_size as f64);

            let modified = None;
            let created = None;

            let tables = sql!(
                r#"
                SELECT count(*) AS count
                FROM information_schema.tables
                WHERE table_schema = database()
                AND table_type = 'BASE TABLE'
                "#
            )
            .with(())
            .first(&mut conn)
            .await?
            .map(|count: i32| count)
            .ok_or_eyre("couldn't count tables")?;

            let indexes = sql!(
                r#"
                SELECT count(*) AS count
                FROM information_schema.statistics
                WHERE table_schema = database()
                "#
            )
            .with(())
            .first(&mut conn)
            .await?
            .map(|count: i32| count)
            .ok_or_eyre("couldn't count indexes")?;

            let triggers = sql!(
                r#"
                SELECT count(*) AS count
                FROM information_schema.triggers
                WHERE trigger_schema = database()
                "#
            )
            .with(())
            .first(&mut conn)
            .await?
            .map(|count: i32| count)
            .ok_or_eyre("couldn't count triggers")?;

            let views = sql!(
                r#"
                SELECT COUNT(*) AS count
                FROM information_schema.views
                WHERE table_schema = database()
                "#
            )
            .with(())
            .first(&mut conn)
            .await?
            .map(|count: i32| count)
            .ok_or_eyre("couldn't count views")?;

            let mut row_counts = sql!(
                r#"
                SELECT TABLE_NAME AS name
                FROM information_schema.tables
                WHERE table_schema = database()
                "#
            )
            .with(())
            .map(&mut conn, |name| Count { name, count: 0 })
            .await?;

            for count in row_counts.iter_mut() {
                count.count = sql!("SELECT count(*) AS count FROM {}", quote_ident(&count.name))
                    .with(())
                    .first(&mut conn)
                    .await?
                    .map(|count: i32| count)
                    .ok_or_eyre("couldn't count rows")?;
            }

            row_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut column_counts = sql!(
                r#"
                SELECT TABLE_NAME AS name
                FROM information_schema.tables
                WHERE table_schema = database()
                "#
            )
            .with(())
            .map(&mut conn, |name| Count { name, count: 0 })
            .await?;

            for count in column_counts.iter_mut() {
                count.count = sql!(
                    r#"
                    SELECT count(*) AS count
                    FROM information_schema.columns
                    WHERE table_schema = database() AND table_name = :table_name
                    "#
                )
                .with(params! {
                    "table_name" => &count.name
                })
                .first(&mut conn)
                .await?
                .map(|count: i32| count)
                .ok_or_eyre("couldn't count columns")?;
            }

            column_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut index_counts = sql!(
                r#"
                SELECT TABLE_NAME AS name
                FROM information_schema.tables
                WHERE table_schema = database()
                "#
            )
            .with(())
            .map(&mut conn, |name| Count { name, count: 0 })
            .await?;

            for count in index_counts.iter_mut() {
                count.count = sql!(
                    r#"
                    SELECT COUNT(*) AS count
                    FROM information_schema.statistics
                    WHERE table_schema = database() AND table_name = :table_name
                    "#
                )
                .with(params! {
                    "table_name" => &count.name
                })
                .first(&mut conn)
                .await?
                .map(|count: i32| count)
                .ok_or_eyre("couldn't count indexes")?;
            }

            index_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            Ok(responses::Overview {
                file_name,
                sqlite_version: None,
                db_size,
                created,
                modified,
                tables,
                indexes,
                triggers,
                views,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let mut conn = self.pool.get_conn().await?;

            let mut tables = Vec::new();
            let mut views = Vec::new();
            for (name, table_type) in sql!(
                r#"
                SELECT TABLE_NAME AS name, TABLE_TYPE AS type
                FROM information_schema.tables
                WHERE table_schema = database()
                ORDER BY TABLE_NAME
                "#
            )
            .with(())
            .fetch::<(String, String), _>(&mut conn)
            .await?
            {
                if table_type == "VIEW" {
                    views.push(name);
                } else {
                    tables.push(Count { name, count: 0 });
                }
            }

            for table in tables.iter_mut() {
                table.count = sql!("SELECT count(*) AS count FROM {}", quote_ident(&table.name))
                    .with(())
                    .first(&mut conn)
                    .await?
                    .map(|count: i32| count)
                    .ok_or_eyre("couldn't count rows")?;
            }

            tables.sort_by_key(|r| r.count);

            Ok(responses::Tables { tables, views })
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let mut conn = self.pool.get_conn().await?;

            let sql = sql!("SHOW CREATE TABLE {}", quote_ident(&name))
                .with(())
                .first(&mut conn)
                .await?
                .and_then(|row: mysql_async::Row| row.get_opt::<String, _>(1))
                .ok_or_eyre("couldn't get table sql")??;

            let row_count = sql!("SELECT count(*) AS count FROM {}", quote_ident(&name))
                .with(())
                .first(&mut conn)
                .await?
                .map(|count: i32| count)
                .ok_or_eyre("couldn't count rows")?;

            let table_size = sql!(
                r#"
                SELECT coalesce(data_length + index_length, 0) AS size
                FROM information_schema.tables
                WHERE table_schema = database() AND table_name = :table_name
                "#
            )
            .with(params! {
                "table_name" => &name
            })
            .first(&mut conn)
            .await?
            .map(|size: i64| size)
            .ok_or_eyre("couldn't get table size")?;
            let table_size = helpers::format_size(table_size as f64);

            let index_count = sql!(
                r#"
                SELECT COUNT(*) AS count
                FROM information_schema.statistics
                WHERE table_schema = database() AND table_name = :table_name
                "#
            )
            .with(params! {
                "table_name" => &name
            })
            .first(&mut conn)
            .await?
            .map(|count: i32| count)
            .ok_or_eyre("couldn't count indexes")?;

            let column_count = sql!(
                r#"
                SELECT count(*) AS count
                FROM information_schema.columns
                WHERE table_schema = database() AND table_name = :table_name
                "#
            )
            .with(params! {
                "table_name" => &name
            })
            .first(&mut conn)
            .await?
            .map(|count: i32| count)
            .ok_or_eyre("couldn't count columns")?;

            Ok(responses::Table {
                name,
                sql: Some(sql),
                row_count,
                table_size,
                index_count,
                column_count,
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let mut conn = self.pool.get_conn().await?;

            let first_column = sql!(
                r#"
                SELECT column_name FROM information_schema.columns
                WHERE table_schema = DATABASE() AND table_name = :table_name
                ORDER BY ordinal_position LIMIT 1
                "#
            )
            .with(params! {
                "table_name" => &name
            })
            .first(&mut conn)
            .await?
            .map(|count: String| count)
            .ok_or_eyre("couldn't get first column")?;

            let offset = (page - 1) * ROWS_PER_PAGE;
            let sql = sql!(
                r#"
                SELECT * FROM {}
                ORDER BY {}
                LIMIT {ROWS_PER_PAGE}
                OFFSET {offset}
                "#,
                quote_ident(&name),
                quote_ident(&first_column),
            );

            let stmt = conn.prep(&sql).await?;
            let columns = stmt
                .columns()
                .iter()
                .map(|c| c.name_str().to_string())
                .collect::<Vec<_>>();

            let columns_len = columns.len();
            let rows = conn
                .exec_iter(&stmt, ())
                .await?
                .map_and_drop(|mut r| {
                    let mut row: Vec<mysql_async::Value> = Vec::with_capacity(columns_len);

                    for i in 0..columns_len {
                        row.push(r.take(i).unwrap())
                    }

                    row
                })
                .await?;
            let rows = rows
                .into_iter()
                .map(|r| {
                    r.into_iter()
                        .map(helpers::mysql_value_to_json)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let mut conn = self.pool.get_conn().await?;

            let table_names = sql!(
                r#"
                SELECT TABLE_NAME AS name
                FROM information_schema.tables
                WHERE table_schema = database()
                "#
            )
            .with(())
            .map(&mut conn, |name: String| name)
            .await?;

            let mut tables = Vec::with_capacity(table_names.len());
            for table_name in table_names {
                let columns = sql!(
                    r#"
                    SELECT COLUMN_NAME AS name
                    FROM information_schema.columns
                    WHERE table_schema = database() AND table_name = :table_name
                    "#
                )
                .with(params! {
                    "table_name" => &table_name
                })
                .map(&mut conn, |name: String| name)
                .await?;

                tables.push(responses::TableWithColumns {
                    table_name,
                    columns,
                });
            }

            tables.sort_by_key(|t| t.table_name.len());

            Ok(responses::TablesWithColumns { tables })
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let mut conn = self.pool.get_conn().await?;

            let stmt = conn.prep(&query).await?;
            let columns = stmt
                .columns()
                .iter()
                .map(|c| c.name_str().to_string())
                .collect::<Vec<_>>();

            let columns_len = columns.len();
            let rows = conn.exec_iter(&stmt, ());
            let rows = tokio::time::timeout(self.query_timeout, rows)
                .await??
                .map_and_drop(|mut r| {
                    let mut row: Vec<mysql_async::Value> = Vec::with_capacity(columns_len);

                    for i in 0..columns_len {
                        row.push(r.take(i).unwrap())
                    }

                    row
                })
                .await?;
            let rows = rows
                .into_iter()
                .map(|r| {
                    r.into_iter()
                        .map(helpers::mysql_value_to_json)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            let mut conn = self.pool.get_conn().await?;

            // Get all tables with columns
            let columns_query = &sql!(
                r#"
                SELECT
                    c.TABLE_NAME,
                    c.COLUMN_NAME,
                    c.DATA_TYPE,
                    c.IS_NULLABLE,
                    c.COLUMN_KEY
                FROM information_schema.columns c
                WHERE c.TABLE_SCHEMA = database()
                ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION
                "#
            );

            let column_rows: Vec<(String, String, String, String, String)> = columns_query
                .with(())
                .map(
                    &mut conn,
                    |(table_name, column_name, data_type, is_nullable, column_key): (
                        String,
                        String,
                        String,
                        String,
                        String,
                    )| {
                        (table_name, column_name, data_type, is_nullable, column_key)
                    },
                )
                .await?;

            let mut table_map: std::collections::HashMap<String, Vec<responses::ErdColumn>> =
                std::collections::HashMap::new();

            for (table_name, column_name, data_type, is_nullable, column_key) in column_rows {
                let column = responses::ErdColumn {
                    name: column_name,
                    data_type,
                    nullable: is_nullable == "YES",
                    is_primary_key: column_key == "PRI",
                };
                table_map.entry(table_name).or_default().push(column);
            }

            let tables: Vec<responses::ErdTable> = table_map
                .into_iter()
                .map(|(name, columns)| responses::ErdTable { name, columns })
                .collect();

            // Get foreign key relationships
            let fk_query = &sql!(
                r#"
                SELECT
                    TABLE_NAME as from_table,
                    COLUMN_NAME as from_column,
                    REFERENCED_TABLE_NAME as to_table,
                    REFERENCED_COLUMN_NAME as to_column
                FROM information_schema.KEY_COLUMN_USAGE
                WHERE TABLE_SCHEMA = database()
                AND REFERENCED_TABLE_NAME IS NOT NULL
                "#
            );

            let relationships: Vec<responses::ErdRelationship> = fk_query
                .with(())
                .map(
                    &mut conn,
                    |(from_table, from_column, to_table, to_column): (
                        String,
                        String,
                        String,
                        String,
                    )| {
                        responses::ErdRelationship {
                            from_table,
                            from_column,
                            to_table,
                            to_column,
                        }
                    },
                )
                .await?;

            Ok(responses::Erd {
                tables,
                relationships,
            })
        }
    }
}

mod duckdb {
    use color_eyre::eyre;
    use color_eyre::eyre::OptionExt;
    use duckdb::{Config, Connection};
    use std::{
        path::Path,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use crate::{
        Database, ROWS_PER_PAGE, helpers,
        responses::{self, Count},
    };

    #[derive(Clone)]
    pub struct Db {
        path: String,
        conn: Arc<Mutex<Connection>>,
        query_timeout: Duration,
    }

    impl Db {
        pub async fn open(path: String, query_timeout: Duration) -> color_eyre::Result<Self> {
            let p = path.to_owned();
            let conn = tokio::task::spawn_blocking(move || {
                let config = Config::default().access_mode(duckdb::AccessMode::ReadWrite)?;
                let conn = Connection::open_with_flags(p, config)?;

                eyre::Ok(conn)
            })
            .await??;

            let c = conn.try_clone()?;
            let tables = tokio::task::spawn_blocking(move || {
                let tables: i32 = c.query_row(
                    &sql!(
                        r#"
                        SELECT count(*)
                        FROM information_schema.tables
                        WHERE table_schema = 'main' AND table_type = 'BASE TABLE'
                        "#
                    ),
                    [],
                    |row| row.get(0),
                )?;

                eyre::Ok(tables)
            })
            .await??;

            tracing::info!(
                "found {tables} table{} in {path}",
                if tables == 1 { "" } else { "s" }
            );
            Ok(Self {
                path,
                query_timeout,
                conn: Arc::new(Mutex::new(conn)),
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let file_name = Path::new(&self.path)
                .file_name()
                .ok_or_eyre("failed to get file name overview")?
                .to_str()
                .ok_or_eyre("file name is not utf-8")?
                .to_owned();

            let metadata = tokio::fs::metadata(&self.path).await?;

            let db_size = helpers::format_size(metadata.len() as f64);
            let modified = Some(metadata.modified()?.into());
            let created = metadata.created().ok().map(Into::into);

            let c = self.conn.clone();
            let (tables, indexes, triggers, views, row_counts, column_counts, index_counts) =
                tokio::task::spawn_blocking(move || {
                    let c = c.lock().expect("could not get lock on connection");

                    let tables: i32 = c.query_row(
                        &sql!(
                            r#"
                            SELECT count(*)
                            FROM information_schema.tables
                            WHERE table_schema = 'main' AND table_type = 'BASE TABLE'
                            "#
                        ),
                        [],
                        |row| row.get(0),
                    )?;

                    let indexes: i32 =
                        c.query_row(&sql!("SELECT count(*) FROM duckdb_indexes;"), [], |row| {
                            row.get(0)
                        })?;

                    let triggers: i32 = c.query_row(
                        &sql!(
                            r#"
                            SELECT count(*)
                            FROM duckdb_constraints
                            WHERE constraint_type = 'TRIGGER'
                            "#
                        ),
                        [],
                        |row| row.get(0),
                    )?;

                    let views: i32 = c.query_row(
                        &sql!(
                            r#"
                            SELECT count(*)
                            FROM information_schema.tables
                            WHERE table_schema = 'main' AND table_type = 'VIEW'
                            "#
                        ),
                        [],
                        |row| row.get(0),
                    )?;

                    let mut table_names_stmt = c.prepare(&sql!(
                        r#"
                            SELECT table_name
                            FROM information_schema.tables
                            WHERE table_schema = 'main' AND table_type = 'BASE TABLE'
                            "#
                    ))?;
                    let table_names = table_names_stmt
                        .query_map([], |row| row.get(0))?
                        .filter_map(|n| n.ok())
                        .collect::<Vec<String>>();

                    let mut row_counts = Vec::with_capacity(table_names.len());
                    for name in table_names.iter() {
                        let count: i32 =
                            c.query_row(&sql!(r#"SELECT count(*) FROM "{name}""#), [], |row| {
                                row.get(0)
                            })?;

                        row_counts.push(Count {
                            name: name.to_owned(),
                            count,
                        });
                    }

                    row_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

                    let mut column_counts = Vec::with_capacity(table_names.len());
                    for name in table_names.iter() {
                        let count: i32 = c.query_row(
                            &sql!("SELECT column_count FROM duckdb_tables WHERE table_name = ?"),
                            [&name],
                            |row| row.get(0),
                        )?;

                        column_counts.push(Count {
                            name: name.to_owned(),
                            count,
                        });
                    }

                    column_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

                    let mut index_counts = Vec::with_capacity(table_names.len());
                    for name in table_names.iter() {
                        let count: i32 = c.query_row(
                            &sql!("SELECT index_count FROM duckdb_tables WHERE table_name = ?"),
                            [&name],
                            |row| row.get(0),
                        )?;

                        index_counts.push(Count {
                            name: name.to_owned(),
                            count,
                        });
                    }

                    index_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

                    eyre::Ok((
                        tables,
                        indexes,
                        triggers,
                        views,
                        row_counts,
                        column_counts,
                        index_counts,
                    ))
                })
                .await??;

            Ok(responses::Overview {
                file_name,
                sqlite_version: None,
                db_size,
                created,
                modified,
                tables,
                indexes,
                triggers,
                views,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let c = self.conn.clone();
            let tables = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let mut table_names_stmt = c.prepare(&sql!(
                    r#"
                        SELECT table_name
                        FROM information_schema.tables
                        WHERE table_schema = 'main' AND table_type = 'BASE TABLE'
                        "#
                ))?;
                let table_names = table_names_stmt
                    .query_map([], |row| row.get(0))?
                    .filter_map(|n| n.ok())
                    .collect::<Vec<String>>();

                let mut counts = Vec::with_capacity(table_names.len());
                for name in table_names {
                    let count: i32 =
                        c.query_row(&sql!(r#"SELECT count(*) FROM "{name}""#), [], |row| {
                            row.get(0)
                        })?;

                    counts.push(Count { name, count });
                }

                counts.sort_by_key(|r| r.count);

                let views = c
                    .prepare(&sql!(
                        r#"
                        SELECT table_name
                        FROM information_schema.tables
                        WHERE table_schema = 'main' AND table_type = 'VIEW'
                        ORDER BY table_name
                        "#
                    ))?
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;

                eyre::Ok(responses::Tables {
                    tables: counts,
                    views,
                })
            })
            .await??;

            Ok(tables)
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let c = self.conn.clone();

            let (name, sql, row_count, table_size, index_count, column_count) =
                tokio::task::spawn_blocking(move || {
                    let c = c.lock().expect("could not get lock on connection");

                    let sql = c.query_row(
                        &sql!("SELECT max(sql) FROM duckdb_views() WHERE schema_name = 'main' AND view_name = ?"),
                        [&name],
                        |row| row.get(0),
                    )?;

                    let row_count: i32 =
                        c.query_row(&sql!(r#"SELECT count(*) FROM "{name}""#), [], |row| {
                            row.get(0)
                        })?;

                    let table_size: i64 = c.query_row(
                        &sql!("SELECT coalesce(max(estimated_size), 0) FROM duckdb_tables WHERE table_name = ?"),
                        [&name],
                        |row| row.get(0),
                    )?;
                    let table_size = helpers::format_size(table_size as f64);

                    let index_count: i32 = c.query_row(
                        &sql!("SELECT coalesce(max(index_count), 0) FROM duckdb_tables WHERE table_name = ?"),
                        [&name],
                        |row| row.get(0),
                    )?;

                    let column_count: i32 = c.query_row(
                        &sql!("SELECT count(*) FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ?"),
                        [&name],
                        |row| row.get(0),
                    )?;

                    eyre::Ok((name, sql, row_count, table_size, index_count, column_count))
                })
                .await??;

            Ok(responses::Table {
                name,
                sql,
                row_count,
                table_size,
                index_count,
                column_count,
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let c = self.conn.clone();

            let (columns, rows) = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let first_column: String =
                    c.query_row(&sql!("SELECT column_name FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ? ORDER BY column_index LIMIT 1"), [&name], |row| row.get(0))?;

                let offset = (page - 1) * ROWS_PER_PAGE;
                let sql = sql!(
                    r#"
                    SELECT * FROM "{name}"
                    ORDER BY "{first_column}"
                    LIMIT {ROWS_PER_PAGE}
                    OFFSET {offset};
                    "#
                );
                let mut stmt = c.prepare(&sql)?;

                let rows = stmt
                    .query_map([], |r| {
                        let mut rows = Vec::new();
                        let mut index = 0;

                        while let Ok(val) = r.get_ref(index) {
                            let val = helpers::duckdb_value_to_json(val);
                            rows.push(val);
                            index += 1;
                        }

                        Ok(rows)
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let columns = stmt.column_names();

                eyre::Ok((columns, rows))
            })
            .await??;

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let c = self.conn.clone();
            tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let mut table_names_stmt = c.prepare(&sql!(
                    r#"
                        SELECT table_name
                        FROM information_schema.tables
                        WHERE table_schema = 'main' AND table_type = 'BASE TABLE'
                        "#
                ))?;
                let table_names = table_names_stmt
                    .query_map([], |row| row.get(0))?
                    .filter_map(|n| n.ok())
                    .collect::<Vec<String>>();

                let mut tables = Vec::with_capacity(table_names.len());
                for table_name in table_names {
                    let sql = sql!(r#"SELECT * FROM "{table_name}" WHERE false"#);
                    let mut stmt = c.prepare(&sql)?;
                    let _ = stmt.query_map([], |_| Ok(()))?;
                    let columns = stmt.column_names();

                    tables.push(responses::TableWithColumns {
                        table_name,
                        columns,
                    });
                }

                tables.sort_by_key(|t| t.table_name.len());

                eyre::Ok(responses::TablesWithColumns { tables })
            })
            .await?
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let c = self.conn.clone();

            let future = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let mut stmt = c.prepare(&query)?;

                let rows = stmt
                    .query_map([], |r| {
                        let mut rows = Vec::new();
                        let mut index = 0;

                        while let Ok(val) = r.get_ref(index) {
                            let val = helpers::duckdb_value_to_json(val);
                            rows.push(val);
                            index += 1;
                        }

                        Ok(rows)
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let columns = stmt.column_names();

                eyre::Ok((columns, rows))
            });

            let (columns, rows) = tokio::time::timeout(self.query_timeout, future).await???;

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            let c = self.conn.clone();
            tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                // Get all tables with columns from information_schema
                let mut col_stmt = c.prepare(&sql!(
                    r#"
                        SELECT
                            table_name,
                            column_name,
                            data_type,
                            is_nullable
                        FROM information_schema.columns
                        WHERE table_schema = current_schema()
                        ORDER BY table_name, ordinal_position
                        "#
                ))?;

                let column_rows = col_stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })?
                    .collect::<Result<Vec<(String, String, String, String)>, _>>()?;

                // Get primary key info - using a query that returns table_name and column_name pairs
                let mut pk_stmt = c.prepare(&sql!(
                    r#"
                        SELECT table_name, unnest(constraint_column_names) as column_name
                        FROM duckdb_constraints()
                        WHERE constraint_type = 'PRIMARY KEY'
                        "#
                ))?;

                let pk_columns: std::collections::HashSet<(String, String)> = pk_stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<_, _>>()?;

                let mut table_map: std::collections::HashMap<String, Vec<responses::ErdColumn>> =
                    std::collections::HashMap::new();

                for (table_name, column_name, data_type, is_nullable) in column_rows {
                    let is_pk = pk_columns.contains(&(table_name.clone(), column_name.clone()));

                    let column = responses::ErdColumn {
                        name: column_name,
                        data_type,
                        nullable: is_nullable == "YES",
                        is_primary_key: is_pk,
                    };
                    table_map.entry(table_name).or_default().push(column);
                }

                let tables: Vec<responses::ErdTable> = table_map
                    .into_iter()
                    .map(|(name, columns)| responses::ErdTable { name, columns })
                    .collect();

                // DuckDB has limited FK support, return empty relationships
                eyre::Ok(responses::Erd {
                    tables,
                    relationships: Vec::new(),
                })
            })
            .await?
        }
    }
}

mod parquet {
    use color_eyre::eyre;
    use color_eyre::eyre::OptionExt;
    use duckdb::Connection;
    use std::{
        path::Path,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use crate::{
        Database, ROWS_PER_PAGE, helpers,
        responses::{self, Count},
    };

    #[derive(Clone)]
    pub struct Db {
        path: String,
        table_name: String,
        conn: Arc<Mutex<Connection>>,
        query_timeout: Duration,
    }

    impl Db {
        pub async fn open(path: String, query_timeout: Duration) -> color_eyre::Result<Self> {
            let p = path.clone();
            let table_name = Path::new(&path)
                .file_stem()
                .ok_or_eyre("failed to get file stem")?
                .to_str()
                .ok_or_eyre("file stem is not utf-8")?
                .to_owned();

            let tn = table_name.clone();
            let conn = tokio::task::spawn_blocking(move || {
                let conn = Connection::open_in_memory()?;

                // Create a view that reads from the parquet file
                conn.execute(
                    &format!(r#"CREATE VIEW "{tn}" AS SELECT * FROM read_parquet('{p}')"#),
                    [],
                )?;

                eyre::Ok(conn)
            })
            .await??;

            tracing::info!("opened parquet file {path} as table '{table_name}'");
            Ok(Self {
                path,
                table_name,
                query_timeout,
                conn: Arc::new(Mutex::new(conn)),
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let file_name = Path::new(&self.path)
                .file_name()
                .ok_or_eyre("failed to get file name")?
                .to_str()
                .ok_or_eyre("file name is not utf-8")?
                .to_owned();

            let metadata = tokio::fs::metadata(&self.path).await?;

            let db_size = helpers::format_size(metadata.len() as f64);
            let modified = Some(metadata.modified()?.into());
            let created = metadata.created().ok().map(Into::into);

            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            let (row_count, column_count) = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let row_count: i32 = c.query_row(
                    &sql!(r#"SELECT count(*) FROM "{table_name}""#),
                    [],
                    |row| row.get(0),
                )?;

                let column_count: i32 = c.query_row(&sql!("SELECT count(*) FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ?"), [&table_name], |row| row.get(0))?;

                eyre::Ok((row_count, column_count))
            })
            .await??;

            let row_counts = vec![Count {
                name: self.table_name.clone(),
                count: row_count,
            }];

            let column_counts = vec![Count {
                name: self.table_name.clone(),
                count: column_count,
            }];

            let index_counts = vec![Count {
                name: self.table_name.clone(),
                count: 0,
            }];

            Ok(responses::Overview {
                file_name,
                sqlite_version: None,
                db_size,
                created,
                modified,
                tables: 1,
                indexes: 0,
                triggers: 0,
                views: 0,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            let count = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let count: i32 =
                    c.query_row(&sql!(r#"SELECT count(*) FROM "{table_name}""#), [], |row| {
                        row.get(0)
                    })?;

                eyre::Ok(count)
            })
            .await??;

            Ok(responses::Tables {
                tables: vec![Count {
                    name: self.table_name.clone(),
                    count,
                }],
                views: Vec::new(),
            })
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let c = self.conn.clone();
            let file_size = tokio::fs::metadata(&self.path).await?.len();

            let (row_count, column_count) = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let row_count: i32 =
                    c.query_row(&sql!(r#"SELECT count(*) FROM "{name}""#), [], |row| {
                        row.get(0)
                    })?;

                let column_count: i32 = c.query_row(&sql!("SELECT count(*) FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ?"), [&name], |row| row.get(0))?;

                eyre::Ok((row_count, column_count))
            })
            .await??;

            Ok(responses::Table {
                name: self.table_name.clone(),
                sql: None,
                row_count,
                index_count: 0,
                column_count,
                table_size: helpers::format_size(file_size as f64),
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let c = self.conn.clone();

            let (columns, rows) = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let first_column: String =
                    c.query_row(&sql!("SELECT column_name FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ? ORDER BY column_index LIMIT 1"), [&name], |row| row.get(0))?;

                let offset = (page - 1) * ROWS_PER_PAGE;
                let sql = sql!(
                    r#"
                    SELECT * FROM "{name}"
                    ORDER BY "{first_column}"
                    LIMIT {ROWS_PER_PAGE}
                    OFFSET {offset};
                    "#
                );
                let mut stmt = c.prepare(&sql)?;

                let rows = stmt
                    .query_map([], |r| {
                        let mut rows = Vec::new();
                        let mut index = 0;

                        while let Ok(val) = r.get_ref(index) {
                            let val = helpers::duckdb_value_to_json(val);
                            rows.push(val);
                            index += 1;
                        }

                        Ok(rows)
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let columns = stmt.column_names();

                eyre::Ok((columns, rows))
            })
            .await??;

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let sql = sql!(r#"SELECT * FROM "{table_name}" WHERE false"#);
                let mut stmt = c.prepare(&sql)?;
                let _ = stmt.query_map([], |_| Ok(()))?;
                let columns = stmt.column_names();

                eyre::Ok(responses::TablesWithColumns {
                    tables: vec![responses::TableWithColumns {
                        table_name,
                        columns,
                    }],
                })
            })
            .await?
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let c = self.conn.clone();

            let future = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let mut stmt = c.prepare(&query)?;

                let rows = stmt
                    .query_map([], |r| {
                        let mut rows = Vec::new();
                        let mut index = 0;

                        while let Ok(val) = r.get_ref(index) {
                            let val = helpers::duckdb_value_to_json(val);
                            rows.push(val);
                            index += 1;
                        }

                        Ok(rows)
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let columns = stmt.column_names();

                eyre::Ok((columns, rows))
            });

            let (columns, rows) = tokio::time::timeout(self.query_timeout, future).await???;

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let mut col_stmt = c.prepare(&sql!(
                    r#"
                        SELECT
                            column_name,
                            data_type,
                            is_nullable
                        FROM information_schema.columns
                        WHERE table_name = ?
                        ORDER BY ordinal_position
                        "#
                ))?;

                let columns = col_stmt
                    .query_map([&table_name], |row| {
                        Ok(responses::ErdColumn {
                            name: row.get::<_, String>(0)?,
                            data_type: row.get::<_, String>(1)?,
                            nullable: row.get::<_, String>(2)? == "YES",
                            is_primary_key: false,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let tables = vec![responses::ErdTable {
                    name: table_name,
                    columns,
                }];

                // Parquet files don't have relationships
                eyre::Ok(responses::Erd {
                    tables,
                    relationships: Vec::new(),
                })
            })
            .await?
        }
    }
}

mod csv {
    use color_eyre::eyre;
    use color_eyre::eyre::OptionExt;
    use duckdb::Connection;
    use std::{
        path::Path,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use crate::{
        Database, ROWS_PER_PAGE, helpers,
        responses::{self, Count},
    };

    #[derive(Clone)]
    pub struct Db {
        path: String,
        table_name: String,
        conn: Arc<Mutex<Connection>>,
        query_timeout: Duration,
    }

    impl Db {
        pub async fn open(path: String, query_timeout: Duration) -> color_eyre::Result<Self> {
            let p = path.clone();
            let table_name = Path::new(&path)
                .file_stem()
                .ok_or_eyre("failed to get file stem")?
                .to_str()
                .ok_or_eyre("file stem is not utf-8")?
                .to_owned();

            let tn = table_name.clone();
            let conn = tokio::task::spawn_blocking(move || {
                let conn = Connection::open_in_memory()?;

                // Create a view that reads from the CSV file
                conn.execute(
                    &format!(r#"CREATE VIEW "{tn}" AS SELECT * FROM read_csv('{p}', header = true, auto_detect = true)"#),
                    [],
                )?;

                eyre::Ok(conn)
            })
            .await??;

            tracing::info!("opened CSV file {path} as table '{table_name}'");
            Ok(Self {
                path,
                table_name,
                query_timeout,
                conn: Arc::new(Mutex::new(conn)),
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let file_name = Path::new(&self.path)
                .file_name()
                .ok_or_eyre("failed to get file name")?
                .to_str()
                .ok_or_eyre("file name is not utf-8")?
                .to_owned();

            let metadata = tokio::fs::metadata(&self.path).await?;

            let db_size = helpers::format_size(metadata.len() as f64);
            let modified = Some(metadata.modified()?.into());
            let created = metadata.created().ok().map(Into::into);

            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            let (row_count, column_count) = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let row_count: i32 = c.query_row(
                    &sql!(r#"SELECT count(*) FROM "{table_name}""#),
                    [],
                    |row| row.get(0),
                )?;

                let column_count: i32 = c.query_row(&sql!("SELECT count(*) FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ?"), [&table_name], |row| row.get(0))?;

                eyre::Ok((row_count, column_count))
            })
            .await??;

            let row_counts = vec![Count {
                name: self.table_name.clone(),
                count: row_count,
            }];

            let column_counts = vec![Count {
                name: self.table_name.clone(),
                count: column_count,
            }];

            let index_counts = vec![Count {
                name: self.table_name.clone(),
                count: 0,
            }];

            Ok(responses::Overview {
                file_name,
                sqlite_version: None,
                db_size,
                created,
                modified,
                tables: 1,
                indexes: 0,
                triggers: 0,
                views: 0,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            let count = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let count: i32 =
                    c.query_row(&sql!(r#"SELECT count(*) FROM "{table_name}""#), [], |row| {
                        row.get(0)
                    })?;

                eyre::Ok(count)
            })
            .await??;

            Ok(responses::Tables {
                tables: vec![Count {
                    name: self.table_name.clone(),
                    count,
                }],
                views: Vec::new(),
            })
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let c = self.conn.clone();
            let file_size = tokio::fs::metadata(&self.path).await?.len();

            let (row_count, column_count) = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let row_count: i32 =
                    c.query_row(&sql!(r#"SELECT count(*) FROM "{name}""#), [], |row| {
                        row.get(0)
                    })?;

                let column_count: i32 = c.query_row(&sql!("SELECT count(*) FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ?"), [&name], |row| row.get(0))?;

                eyre::Ok((row_count, column_count))
            })
            .await??;

            Ok(responses::Table {
                name: self.table_name.clone(),
                sql: None,
                row_count,
                index_count: 0,
                column_count,
                table_size: helpers::format_size(file_size as f64),
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let c = self.conn.clone();

            let (columns, rows) = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let first_column: String =
                    c.query_row(&sql!("SELECT column_name FROM duckdb_columns() WHERE schema_name = 'main' AND table_name = ? ORDER BY column_index LIMIT 1"), [&name], |row| row.get(0))?;

                let offset = (page - 1) * ROWS_PER_PAGE;
                let sql = sql!(
                    r#"
                    SELECT * FROM "{name}"
                    ORDER BY "{first_column}"
                    LIMIT {ROWS_PER_PAGE}
                    OFFSET {offset};
                    "#
                );
                let mut stmt = c.prepare(&sql)?;

                let rows = stmt
                    .query_map([], |r| {
                        let mut rows = Vec::new();
                        let mut index = 0;

                        while let Ok(val) = r.get_ref(index) {
                            let val = helpers::duckdb_value_to_json(val);
                            rows.push(val);
                            index += 1;
                        }

                        Ok(rows)
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let columns = stmt.column_names();

                eyre::Ok((columns, rows))
            })
            .await??;

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let sql = sql!(r#"SELECT * FROM "{table_name}" WHERE false"#);
                let mut stmt = c.prepare(&sql)?;
                let _ = stmt.query_map([], |_| Ok(()))?;
                let columns = stmt.column_names();

                eyre::Ok(responses::TablesWithColumns {
                    tables: vec![responses::TableWithColumns {
                        table_name,
                        columns,
                    }],
                })
            })
            .await?
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let c = self.conn.clone();

            let future = tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let mut stmt = c.prepare(&query)?;

                let rows = stmt
                    .query_map([], |r| {
                        let mut rows = Vec::new();
                        let mut index = 0;

                        while let Ok(val) = r.get_ref(index) {
                            let val = helpers::duckdb_value_to_json(val);
                            rows.push(val);
                            index += 1;
                        }

                        Ok(rows)
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let columns = stmt.column_names();

                eyre::Ok((columns, rows))
            });

            let (columns, rows) = tokio::time::timeout(self.query_timeout, future).await???;

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            let c = self.conn.clone();
            let table_name = self.table_name.clone();
            tokio::task::spawn_blocking(move || {
                let c = c.lock().expect("could not get lock on connection");

                let mut col_stmt = c.prepare(&sql!(
                    r#"
                        SELECT
                            column_name,
                            data_type,
                            is_nullable
                        FROM information_schema.columns
                        WHERE table_name = ?
                        ORDER BY ordinal_position
                        "#
                ))?;

                let columns = col_stmt
                    .query_map([&table_name], |row| {
                        Ok(responses::ErdColumn {
                            name: row.get::<_, String>(0)?,
                            data_type: row.get::<_, String>(1)?,
                            nullable: row.get::<_, String>(2)? == "YES",
                            is_primary_key: false,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let tables = vec![responses::ErdTable {
                    name: table_name,
                    columns,
                }];

                // CSV files don't have relationships
                eyre::Ok(responses::Erd {
                    tables,
                    relationships: Vec::new(),
                })
            })
            .await?
        }
    }
}

mod clickhouse {
    use clickhouse::Client;
    use std::time::Duration;

    use crate::{
        Database, ROWS_PER_PAGE,
        responses::{self, Count},
    };

    #[derive(Clone)]
    pub struct Db {
        conn: Client,
        database: String,
        query_timeout: Duration,
    }

    #[derive(serde::Deserialize, clickhouse::Row, Debug)]
    pub struct ClickhouseCount {
        pub name: String,
        pub count: u64,
    }

    #[derive(serde::Deserialize)]
    struct JsonCompactMeta {
        name: String,
    }

    #[derive(serde::Deserialize)]
    struct JsonCompact {
        meta: Vec<JsonCompactMeta>,
        data: Vec<Vec<serde_json::Value>>,
    }

    async fn fetch_count(query: clickhouse::query::Query) -> color_eyre::Result<i32> {
        Ok(query.fetch_one::<u64>().await? as i32)
    }

    fn quote_ident(name: &str) -> String {
        format!("`{}`", name.replace('`', "\\`"))
    }

    impl Db {
        async fn fetch_json_compact(
            &self,
            sql: &str,
        ) -> color_eyre::Result<(Vec<String>, Vec<Vec<serde_json::Value>>)> {
            let bytes = self
                .conn
                .query(sql)
                .fetch_bytes("JSONCompact")?
                .collect()
                .await?;

            if bytes.iter().all(u8::is_ascii_whitespace) {
                return Ok((Vec::new(), Vec::new()));
            }

            let JsonCompact { meta, data } = serde_json::from_slice(&bytes)?;
            let columns = meta.into_iter().map(|m| m.name).collect();

            Ok((columns, data))
        }
    }

    impl Db {
        pub async fn open(
            url: String,
            user: String,
            password: String,
            database: String,
            query_timeout: Duration,
        ) -> color_eyre::Result<Self> {
            let conn = Client::default()
                .with_url(url)
                .with_user(user)
                .with_password(password)
                .with_database(&database);

            let tables = fetch_count(conn.query(&sql!(
                r#"
                    SELECT count(*)
                    FROM system.tables
                    WHERE database = currentDatabase()
                    "#
            )))
            .await?;

            tracing::info!(
                "found {tables} table{} in {database}",
                if tables == 1 { "" } else { "s" }
            );

            Ok(Self {
                conn,
                database,
                query_timeout,
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let file_name = self.database.to_owned();

            let db_size: String = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT formatReadableSize(sum(bytes))
                        FROM system.parts
                        WHERE database = currentDatabase()
                        AND active
                        "#
                ))
                .fetch_one()
                .await?;
            let modified = None;
            let created = None;

            let tables = fetch_count(self.conn.query(&sql!(
                r#"
                    SELECT count(*)
                    FROM system.tables
                    WHERE database = currentDatabase()
                    "#
            )))
            .await?;

            let indexes = fetch_count(self.conn.query(&sql!(
                r#"
                    SELECT count(*)
                    FROM system.columns
                    WHERE database = currentDatabase()
                    AND (is_in_primary_key = true OR is_in_sorting_key = true)
                    "#
            )))
            .await?;

            let triggers: i32 = 0;

            let views = fetch_count(self.conn.query(&sql!(
                r#"
                    SELECT count(*)
                    FROM system.tables
                    WHERE database = currentDatabase()
                    AND engine = 'View'
                    "#
            )))
            .await?;

            let mut row_counts = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT name
                        FROM system.tables
                        WHERE database = currentDatabase()
                        "#
                ))
                .fetch_all()
                .await?
                .into_iter()
                .map(|name: String| Count { name, count: 0 })
                .collect::<Vec<_>>();

            for count in row_counts.iter_mut() {
                count.count = fetch_count(
                    self.conn
                        .query(&sql!("SELECT count(*) FROM {}", quote_ident(&count.name))),
                )
                .await?;
            }

            row_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut column_counts = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT table AS name, count() AS count
                        FROM system.columns
                        WHERE database = currentDatabase()
                        GROUP BY table
                        "#
                ))
                .fetch_all::<ClickhouseCount>()
                .await?;

            column_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut index_counts = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT name
                        FROM system.tables
                        WHERE database = currentDatabase()
                        "#
                ))
                .fetch_all()
                .await?
                .into_iter()
                .map(|name: String| Count { name, count: 0 })
                .collect::<Vec<_>>();

            for count in index_counts.iter_mut() {
                count.count = fetch_count(
                    self.conn
                        .query(&sql!(
                            r#"
                                SELECT count(*)
                                FROM system.columns
                                WHERE database = currentDatabase()
                                AND table = ?
                                AND (is_in_primary_key = true OR is_in_sorting_key = true)
                                "#
                        ))
                        .bind(&count.name),
                )
                .await?;
            }

            index_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            Ok(responses::Overview {
                file_name,
                sqlite_version: None,
                db_size,
                created,
                modified,
                tables,
                indexes,
                triggers,
                views,
                row_counts,
                column_counts: column_counts
                    .into_iter()
                    .map(|ClickhouseCount { name, count }| Count {
                        name,
                        count: count as i32,
                    })
                    .collect(),
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let mut tables = Vec::new();
            let mut views = Vec::new();
            for (name, is_view) in self
                .conn
                .query(&sql!(
                    r#"
                        SELECT name, engine = 'View'
                        FROM system.tables
                        WHERE database = currentDatabase()
                        ORDER BY name
                        "#
                ))
                .fetch_all::<(String, bool)>()
                .await?
            {
                if is_view {
                    views.push(name);
                } else {
                    tables.push(Count { name, count: 0 });
                }
            }

            for count in tables.iter_mut() {
                count.count = fetch_count(
                    self.conn
                        .query(&sql!("SELECT count(*) FROM {}", quote_ident(&count.name))),
                )
                .await?;
            }

            tables.sort_by_key(|r| r.count);

            Ok(responses::Tables { tables, views })
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let sql: String = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT create_table_query
                        FROM system.tables
                        WHERE database = currentDatabase()
                        AND table = ?
                        "#
                ))
                .bind(&name)
                .fetch_one()
                .await?;

            let row_count = fetch_count(
                self.conn
                    .query(&sql!("SELECT count(*) FROM {}", quote_ident(&name))),
            )
            .await?;

            let table_size = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT
                        formatReadableSize(sum(bytes)) as size
                        FROM system.parts WHERE table = ?
                        "#
                ))
                .bind(&name)
                .fetch_one::<String>()
                .await?;

            let index_count = fetch_count(
                self.conn
                    .query(&sql!(
                        r#"
                            SELECT count(*)
                            FROM system.columns
                            WHERE database = currentDatabase()
                            AND table = ?
                            AND (is_in_primary_key = true OR is_in_sorting_key = true)
                            "#
                    ))
                    .bind(&name),
            )
            .await?;

            let column_count = fetch_count(
                self.conn
                    .query(&sql!(
                        r#"
                            SELECT count() AS count
                            FROM system.columns
                            WHERE database = currentDatabase()
                            AND table =  ?
                            "#
                    ))
                    .bind(&name),
            )
            .await?;

            Ok(responses::Table {
                name,
                sql: Some(sql),
                row_count,
                table_size,
                index_count,
                column_count,
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let first_column: String = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT name
                        FROM system.columns
                        WHERE database = currentDatabase()
                        AND table = ?
                        ORDER BY position
                        LIMIT 1
                        "#
                ))
                .bind(&name)
                .fetch_one()
                .await?;

            let offset = (page - 1) * ROWS_PER_PAGE;
            let sql = sql!(
                r#"
                SELECT * FROM {}
                ORDER BY {}
                LIMIT {ROWS_PER_PAGE}
                OFFSET {offset}
                "#,
                quote_ident(&name),
                quote_ident(&first_column),
            );

            let (columns, rows) = self.fetch_json_compact(&sql).await?;

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let table_names = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT name
                        FROM system.tables
                        WHERE database = currentDatabase()
                        "#
                ))
                .fetch_all::<String>()
                .await?;

            let mut tables = Vec::with_capacity(table_names.len());
            for table_name in table_names {
                let columns = self
                    .conn
                    .query(&sql!(
                        r#"
                            SELECT name
                            FROM system.columns
                            WHERE database = currentDatabase()
                            AND table = ?
                            ORDER BY position
                            "#
                    ))
                    .bind(&table_name)
                    .fetch_all::<String>()
                    .await?;

                tables.push(responses::TableWithColumns {
                    table_name,
                    columns,
                });
            }

            Ok(responses::TablesWithColumns { tables })
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let query = query.trim().trim_end_matches(';');
            let (columns, rows) =
                tokio::time::timeout(self.query_timeout, self.fetch_json_compact(query)).await??;

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            // Get all tables with columns from system.columns
            #[derive(clickhouse::Row, serde::Deserialize)]
            struct ColumnInfo {
                table: String,
                name: String,
                #[serde(rename = "type")]
                data_type: String,
                is_in_primary_key: u8,
            }

            let column_rows = self
                .conn
                .query(&sql!(
                    r#"
                        SELECT
                            table,
                            name,
                            type,
                            is_in_primary_key
                        FROM system.columns
                        WHERE database = currentDatabase()
                        ORDER BY table, position
                        "#
                ))
                .fetch_all::<ColumnInfo>()
                .await?;

            let mut table_map: std::collections::HashMap<String, Vec<responses::ErdColumn>> =
                std::collections::HashMap::new();

            for row in column_rows {
                let column = responses::ErdColumn {
                    name: row.name,
                    data_type: row.data_type,
                    nullable: false, // ClickHouse handles nullability differently via Nullable(T)
                    is_primary_key: row.is_in_primary_key == 1,
                };
                table_map.entry(row.table).or_default().push(column);
            }

            let tables: Vec<responses::ErdTable> = table_map
                .into_iter()
                .map(|(name, columns)| responses::ErdTable { name, columns })
                .collect();

            // ClickHouse doesn't support foreign keys, return empty relationships
            Ok(responses::Erd {
                tables,
                relationships: Vec::new(),
            })
        }
    }
}

mod mssql {
    use std::{sync::Arc, time::Duration};

    use color_eyre::eyre::OptionExt;
    use futures::{StreamExt, TryStreamExt};
    use tiberius::{Client, Config};
    use tokio::{net::TcpStream, sync::Mutex};

    use crate::{
        Database, ROWS_PER_PAGE,
        helpers::{self, mssql_value_to_json},
        responses::{self, Count},
    };

    #[derive(Clone)]
    pub struct Db {
        client: Arc<Mutex<Client<tokio_util::compat::Compat<TcpStream>>>>,
        query_timeout: Duration,
    }

    fn quote_ident(name: &str) -> String {
        format!("[{}]", name.replace(']', "]]"))
    }

    impl Db {
        pub async fn open(connection: String, query_timeout: Duration) -> color_eyre::Result<Self> {
            use tokio_util::compat::TokioAsyncWriteCompatExt;

            let config = Config::from_ado_string(&connection)?;
            let tcp = tokio::net::TcpStream::connect(config.get_addr()).await?;
            tcp.set_nodelay(true)?;

            let mut client = Client::connect(config, tcp.compat_write()).await?;

            let tables: i32 = client
                .query(
                    &sql!(
                        r#"
                        SELECT COUNT(*) AS count
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count tables")?;

            tracing::info!(
                "found {tables} table{} in {connection}",
                if tables == 1 { "" } else { "s" }
            );

            Ok(Self {
                client: Arc::new(Mutex::new(client)),
                query_timeout,
            })
        }
    }

    impl Database for Db {
        async fn overview(&self) -> color_eyre::Result<responses::Overview> {
            let mut client = self.client.lock().await;

            let file_name = client
                .query(
                    &sql!(
                        r#"
                        SELECT DB_NAME() AS name;
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get::<&str, &str>("name").map(ToOwned::to_owned))
                .ok_or_eyre("couldn't get database name")?;

            let db_size: i64 = client
                .query(
                    &sql!(
                        r#"
                        SELECT SUM(a.total_pages * 8) AS size_kb
                        FROM sys.tables t
                        JOIN sys.indexes i ON t.object_id = i.object_id
                        JOIN sys.partitions p ON i.object_id = p.object_id AND i.index_id = p.index_id
                        JOIN sys.allocation_units a ON p.partition_id = a.container_id;
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("size_kb"))
                .ok_or_eyre("couldn't get database size")?;
            let db_size = helpers::format_size(db_size as f64);

            let modified = None;
            let created = None;

            let tables: i32 = client
                .query(
                    &sql!(
                        r#"
                        SELECT COUNT(*) AS count
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count tables")?;

            let indexes: i32 = client
                .query(
                    &sql!(
                        r#"
                        SELECT COUNT(*) AS count
                        FROM sys.stats s
                        JOIN sys.tables t ON s.object_id = t.object_id
                        JOIN sys.schemas sc ON t.schema_id = sc.schema_id
                        WHERE sc.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count indexes")?;

            let triggers: i32 = client
                .query(
                    &sql!(
                        r#"
                        SELECT COUNT(*) AS count
                        FROM sys.triggers t
                        JOIN sys.tables tbl ON t.parent_id = tbl.object_id
                        JOIN sys.schemas s ON tbl.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count triggers")?;

            let views: i32 = client
                .query(
                    &sql!(
                        r#"
                        SELECT COUNT(*) AS count
                        FROM sys.views v
                        JOIN sys.schemas s ON v.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count triggers")?;

            let mut row_counts = client
                .query(
                    &sql!(
                        r#"
                        SELECT t.name AS name
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row_stream()
                .try_filter_map(|row| {
                    let out = Ok(row.get::<&str, &str>("name").map(ToOwned::to_owned));
                    async { out }
                })
                .map_ok(|name| Count { name, count: 0 })
                .filter_map(|count| async { count.ok() })
                .collect::<Vec<_>>()
                .await;

            for count in row_counts.iter_mut() {
                let sql = sql!("SELECT count(*) AS count FROM {}", quote_ident(&count.name));

                count.count = client
                    .query(sql, &[])
                    .await?
                    .into_row()
                    .await?
                    .and_then(|row| row.get("count"))
                    .ok_or_eyre("couldn't count rows")?;
            }

            row_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut column_counts = client
                .query(
                    &sql!(
                        r#"
                        SELECT t.name AS name
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row_stream()
                .try_filter_map(|row| {
                    let out = Ok(row.get::<&str, &str>("name").map(ToOwned::to_owned));
                    async { out }
                })
                .map_ok(|name| Count {
                    name: name.to_owned(),
                    count: 0,
                })
                .filter_map(|count| async { count.ok() })
                .collect::<Vec<_>>()
                .await;

            for count in column_counts.iter_mut() {
                count.count = client
                    .query(
                        &sql!(
                            r#"
                            SELECT COUNT(*) AS count
                            FROM sys.columns c
                            JOIN sys.tables t ON c.object_id = t.object_id
                            JOIN sys.schemas s ON t.schema_id = s.schema_id
                            WHERE s.name = SCHEMA_NAME()
                            AND t.name = @P1;
                            "#
                        ),
                        &[&count.name],
                    )
                    .await?
                    .into_row()
                    .await?
                    .and_then(|row| row.get("count"))
                    .ok_or_eyre("couldn't count columns")?;
            }

            column_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            let mut index_counts = client
                .query(
                    &sql!(
                        r#"
                        SELECT t.name AS name
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row_stream()
                .try_filter_map(|row| {
                    let out = Ok(row.get::<&str, &str>("name").map(ToOwned::to_owned));
                    async { out }
                })
                .map_ok(|name| Count {
                    name: name.to_owned(),
                    count: 0,
                })
                .filter_map(|count| async { count.ok() })
                .collect::<Vec<_>>()
                .await;

            for count in index_counts.iter_mut() {
                count.count = client
                    .query(
                        &sql!(
                            r#"
                            SELECT COUNT(*) AS count
                            FROM sys.stats s
                            JOIN sys.tables t ON s.object_id = t.object_id
                            JOIN sys.schemas sc ON t.schema_id = sc.schema_id
                            WHERE sc.name = SCHEMA_NAME()
                            AND t.name = @P1;
                            "#
                        ),
                        &[&count.name],
                    )
                    .await?
                    .into_row()
                    .await?
                    .and_then(|row| row.get("count"))
                    .ok_or_eyre("couldn't count indexes")?;
            }

            index_counts.sort_by_key(|c| std::cmp::Reverse(c.count));

            Ok(responses::Overview {
                file_name,
                sqlite_version: None,
                db_size,
                created,
                modified,
                tables,
                indexes,
                triggers,
                views,
                row_counts,
                column_counts,
                index_counts,
            })
        }

        async fn tables(&self) -> color_eyre::Result<responses::Tables> {
            let mut client = self.client.lock().await;

            let mut tables = client
                .query(
                    &sql!(
                        r#"
                        SELECT t.name AS name
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row_stream()
                .try_filter_map(|row| {
                    let out = Ok(row.get::<&str, &str>("name").map(ToOwned::to_owned));
                    async { out }
                })
                .map_ok(|name| Count { name, count: 0 })
                .filter_map(|count| async { count.ok() })
                .collect::<Vec<_>>()
                .await;

            for count in tables.iter_mut() {
                let sql = sql!("SELECT count(*) AS count FROM {}", quote_ident(&count.name));

                count.count = client
                    .query(sql, &[])
                    .await?
                    .into_row()
                    .await?
                    .and_then(|row| row.get("count"))
                    .ok_or_eyre("couldn't count rows")?;
            }

            tables.sort_by_key(|c| std::cmp::Reverse(c.count));

            let views = client
                .query(
                    &sql!(
                        r#"
                        SELECT v.name AS name
                        FROM sys.views v
                        JOIN sys.schemas s ON v.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME()
                        ORDER BY v.name;
                        "#
                    ),
                    &[],
                )
                .await?
                .into_first_result()
                .await?
                .into_iter()
                .filter_map(|row| row.get::<&str, &str>("name").map(ToOwned::to_owned))
                .collect();

            Ok(responses::Tables { tables, views })
        }

        async fn table(&self, name: String) -> color_eyre::Result<responses::Table> {
            let mut client = self.client.lock().await;

            let row_count: i32 = client
                .query(
                    sql!("SELECT count(*) AS count FROM {}", quote_ident(&name)),
                    &[],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count rows")?;

            let table_size: i64 = client
                .query(
                    &sql!(
                        r#"
                        SELECT ISNULL(SUM(a.total_pages), 0) * 8 AS size_kb
                        FROM sys.partitions p
                        JOIN sys.allocation_units a ON p.partition_id = a.container_id
                        JOIN sys.tables t ON p.object_id = t.object_id
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME() AND t.name = @P1;
                        "#
                    ),
                    &[&name],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("size_kb"))
                .ok_or_eyre("couldn't count rows")?;
            let table_size = helpers::format_size(table_size as f64);

            let index_count: i32 = client
                .query(
                    &sql!(
                        r#"
                        SELECT COUNT(*) AS count
                        FROM sys.stats s
                        JOIN sys.tables t ON s.object_id = t.object_id
                        JOIN sys.schemas sc ON t.schema_id = sc.schema_id
                        WHERE sc.name = SCHEMA_NAME() AND t.name = @P1;
                        "#
                    ),
                    &[&name],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count indexes")?;

            let column_count: i32 = client
                .query(
                    &sql!(
                        r#"
                        SELECT COUNT(*) AS count
                        FROM sys.columns c
                        JOIN sys.objects t ON c.object_id = t.object_id
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME() AND t.name = @P1;
                        "#
                    ),
                    &[&name],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get("count"))
                .ok_or_eyre("couldn't count columns")?;

            Ok(responses::Table {
                name,
                sql: None,
                row_count,
                table_size,
                index_count,
                column_count,
            })
        }

        async fn table_data(
            &self,
            name: String,
            page: i32,
        ) -> color_eyre::Result<responses::TableData> {
            let mut client = self.client.lock().await;

            let first_column: String = client
                .query(
                    &sql!(
                        r#"
                        SELECT TOP 1 column_name AS name
                        FROM information_schema.columns
                        WHERE table_schema = SCHEMA_NAME()
                        AND table_name = @P1
                        ORDER BY ordinal_position;
                        "#
                    ),
                    &[&name],
                )
                .await?
                .into_row()
                .await?
                .and_then(|row| row.get::<&str, &str>("name").map(ToOwned::to_owned))
                .ok_or_eyre("couldn't count columns")?;

            let offset = (page - 1) * ROWS_PER_PAGE;
            let sql = sql!(
                r#"
                SELECT * FROM {}
                ORDER BY {}
                OFFSET {offset} ROWS FETCH NEXT {ROWS_PER_PAGE} ROWS ONLY;
                "#,
                quote_ident(&name),
                quote_ident(&first_column),
            );

            let mut query = client.query(sql, &[]).await?;
            let columns: Vec<String> = query
                .columns()
                .await?
                .unwrap_or_default()
                .iter()
                .map(|c| c.name().to_owned())
                .collect();

            let rows = query
                .into_row_stream()
                .map_ok(|row| row.into_iter().map(mssql_value_to_json).collect::<Vec<_>>())
                .filter_map(|count| async { count.ok() })
                .collect::<Vec<_>>()
                .await;

            Ok(responses::TableData { columns, rows })
        }

        async fn tables_with_columns(&self) -> color_eyre::Result<responses::TablesWithColumns> {
            let mut client = self.client.lock().await;

            let table_names = client
                .query(
                    &sql!(
                        r#"
                        SELECT t.name AS name
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME();
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row_stream()
                .try_filter_map(|row| {
                    let out = Ok(row.get::<&str, &str>("name").map(ToOwned::to_owned));
                    async { out }
                })
                .filter_map(|count| async { count.ok() })
                .collect::<Vec<_>>()
                .await;

            let mut tables = Vec::with_capacity(table_names.len());
            for table_name in table_names {
                let columns = client
                    .query(
                        &sql!(
                            r#"
                            SELECT column_name AS name
                            FROM information_schema.columns
                            WHERE table_schema = SCHEMA_NAME()
                            AND table_name = @P1;
                            "#
                        ),
                        &[&table_name],
                    )
                    .await?
                    .into_row_stream()
                    .try_filter_map(|row| {
                        let out = Ok(row.get::<&str, &str>("name").map(ToOwned::to_owned));
                        async { out }
                    })
                    .filter_map(|count| async { count.ok() })
                    .collect::<Vec<_>>()
                    .await;

                tables.push(responses::TableWithColumns {
                    table_name,
                    columns,
                });
            }

            tables.sort_by_key(|t| t.table_name.len());
            Ok(responses::TablesWithColumns { tables })
        }

        async fn query(&self, query: String) -> color_eyre::Result<responses::Query> {
            let mut client = self.client.lock().await;

            let mut query = client.query(query, &[]).await?;
            let columns: Vec<String> = query
                .columns()
                .await?
                .unwrap_or_default()
                .iter()
                .map(|c| c.name().to_owned())
                .collect();

            let rows = tokio::time::timeout(
                self.query_timeout,
                query
                    .into_row_stream()
                    .map_ok(|row| row.into_iter().map(mssql_value_to_json).collect::<Vec<_>>())
                    .filter_map(|count| async { count.ok() })
                    .collect::<Vec<_>>(),
            )
            .await?;

            Ok(responses::Query { columns, rows })
        }

        async fn erd(&self) -> color_eyre::Result<responses::Erd> {
            let mut client = self.client.lock().await;

            // Get all tables with columns
            let column_rows = client
                .query(
                    &sql!(
                        r#"
                        SELECT
                            t.name AS table_name,
                            c.name AS column_name,
                            ty.name AS data_type,
                            c.is_nullable,
                            CASE WHEN ic.object_id IS NOT NULL THEN 1 ELSE 0 END AS is_primary_key
                        FROM sys.tables t
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        JOIN sys.columns c ON t.object_id = c.object_id
                        JOIN sys.types ty ON c.user_type_id = ty.user_type_id
                        LEFT JOIN sys.indexes i ON t.object_id = i.object_id AND i.is_primary_key = 1
                        LEFT JOIN sys.index_columns ic ON i.object_id = ic.object_id
                            AND i.index_id = ic.index_id
                            AND c.column_id = ic.column_id
                        WHERE s.name = SCHEMA_NAME()
                        ORDER BY t.name, c.column_id
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row_stream()
                .try_filter_map(|row| {
                    let table_name = row.get::<&str, &str>("table_name").map(ToOwned::to_owned);
                    let column_name = row.get::<&str, &str>("column_name").map(ToOwned::to_owned);
                    let data_type = row.get::<&str, &str>("data_type").map(ToOwned::to_owned);
                    let is_nullable = row.get::<bool, &str>("is_nullable");
                    let is_pk = row.get::<i32, &str>("is_primary_key");

                    let out = match (table_name, column_name, data_type, is_nullable, is_pk) {
                        (Some(tn), Some(cn), Some(dt), Some(nullable), Some(pk)) => {
                            Ok(Some((tn, cn, dt, nullable, pk == 1)))
                        }
                        _ => Ok(None),
                    };
                    async { out }
                })
                .filter_map(|r| async { r.ok() })
                .collect::<Vec<_>>()
                .await;

            let mut table_map: std::collections::HashMap<String, Vec<responses::ErdColumn>> =
                std::collections::HashMap::new();

            for (table_name, column_name, data_type, is_nullable, is_pk) in column_rows {
                let column = responses::ErdColumn {
                    name: column_name,
                    data_type,
                    nullable: is_nullable,
                    is_primary_key: is_pk,
                };
                table_map.entry(table_name).or_default().push(column);
            }

            let tables: Vec<responses::ErdTable> = table_map
                .into_iter()
                .map(|(name, columns)| responses::ErdTable { name, columns })
                .collect();

            // Get foreign key relationships
            let fk_rows = client
                .query(
                    &sql!(
                        r#"
                        SELECT
                            OBJECT_NAME(fk.parent_object_id) AS from_table,
                            COL_NAME(fkc.parent_object_id, fkc.parent_column_id) AS from_column,
                            OBJECT_NAME(fk.referenced_object_id) AS to_table,
                            COL_NAME(fkc.referenced_object_id, fkc.referenced_column_id) AS to_column
                        FROM sys.foreign_keys fk
                        JOIN sys.foreign_key_columns fkc ON fk.object_id = fkc.constraint_object_id
                        JOIN sys.tables t ON fk.parent_object_id = t.object_id
                        JOIN sys.schemas s ON t.schema_id = s.schema_id
                        WHERE s.name = SCHEMA_NAME()
                        "#
                    ),
                    &[],
                )
                .await?
                .into_row_stream()
                .try_filter_map(|row| {
                    let from_table = row.get::<&str, &str>("from_table").map(ToOwned::to_owned);
                    let from_column = row.get::<&str, &str>("from_column").map(ToOwned::to_owned);
                    let to_table = row.get::<&str, &str>("to_table").map(ToOwned::to_owned);
                    let to_column = row.get::<&str, &str>("to_column").map(ToOwned::to_owned);

                    let out = match (from_table, from_column, to_table, to_column) {
                        (Some(ft), Some(fc), Some(tt), Some(tc)) => {
                            Ok(Some(responses::ErdRelationship {
                                from_table: ft,
                                from_column: fc,
                                to_table: tt,
                                to_column: tc,
                            }))
                        }
                        _ => Ok(None),
                    };
                    async { out }
                })
                .filter_map(|r| async { r.ok() })
                .collect::<Vec<_>>()
                .await;

            Ok(responses::Erd {
                tables,
                relationships: fk_rows,
            })
        }
    }
}

mod helpers {
    use duckdb::types::ValueRef as DuckdbValue;
    use libsql::Value as LibsqlValue;
    use mysql_async::Value as MysqlValue;
    use tiberius::ColumnData;
    use tokio_rusqlite::types::ValueRef as SqliteValue;
    use warp::Filter;

    pub fn with_state<T: Clone + Send>(
        state: &T,
    ) -> impl Filter<Extract = (T,), Error = std::convert::Infallible> + Clone + use<T> {
        let state = state.to_owned();
        warp::any().map(move || state.clone())
    }

    pub fn format_size(mut size: f64) -> String {
        const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
        let mut unit = 0;

        while size >= 1024.0 && unit < UNITS.len() - 1 {
            size /= 1024.0;
            unit += 1;
        }

        format!("{:.2} {}", size, UNITS[unit])
    }

    pub fn rusqlite_value_to_json(v: SqliteValue) -> serde_json::Value {
        use SqliteValue::*;
        match v {
            Null => serde_json::Value::Null,
            Integer(x) => serde_json::json!(x),
            Real(x) => serde_json::json!(x),
            Text(s) => serde_json::Value::String(String::from_utf8_lossy(s).into_owned()),
            Blob(s) => serde_json::json!(s),
        }
    }

    pub fn libsql_value_to_json(v: LibsqlValue) -> serde_json::Value {
        use LibsqlValue::*;
        match v {
            Null => serde_json::Value::Null,
            Integer(x) => serde_json::json!(x),
            Real(x) => serde_json::json!(x),
            Text(s) => serde_json::Value::String(s),
            Blob(s) => serde_json::json!(s),
        }
    }

    pub fn mysql_value_to_json(v: MysqlValue) -> serde_json::Value {
        use MysqlValue::*;
        match v {
            NULL => serde_json::Value::Null,
            Bytes(b) => serde_json::Value::String(String::from_utf8_lossy(&b).into_owned()),
            Int(x) => serde_json::json!(x),
            UInt(x) => serde_json::json!(x),
            Float(x) => serde_json::json!(x),
            Double(x) => serde_json::json!(x),
            Date(y, m, d, 0, 0, 0, 0) => serde_json::Value::String(format!("{y:04}-{m:02}-{d:02}")),
            Date(y, m, d, h, i, s, 0) => {
                serde_json::Value::String(format!("{y:04}-{m:02}-{d:02} {h:02}:{i:02}:{s:02}"))
            }
            Date(y, m, d, h, i, s, us) => serde_json::Value::String(format!(
                "{y:04}-{m:02}-{d:02} {h:02}:{i:02}:{s:02}.{us:06}"
            )),
            Time(neg, d, h, i, s, us) => {
                let sign = if neg { "-" } else { "" };
                let hours = d * 24 + h as u32;
                serde_json::Value::String(if us == 0 {
                    format!("{sign}{hours:02}:{i:02}:{s:02}")
                } else {
                    format!("{sign}{hours:02}:{i:02}:{s:02}.{us:06}")
                })
            }
        }
    }

    pub fn duckdb_value_to_json(v: DuckdbValue) -> serde_json::Value {
        use DuckdbValue::*;
        match v {
            Null => serde_json::Value::Null,
            Boolean(b) => serde_json::Value::Bool(b),
            TinyInt(x) => serde_json::json!(x),
            SmallInt(x) => serde_json::json!(x),
            Int(x) => serde_json::json!(x),
            BigInt(x) => serde_json::json!(x),
            HugeInt(x) => serde_json::Number::from_i128(x)
                .map(serde_json::Value::Number)
                .unwrap_or_else(|| serde_json::Value::String(x.to_string())),
            UTinyInt(x) => serde_json::json!(x),
            USmallInt(x) => serde_json::json!(x),
            UInt(x) => serde_json::json!(x),
            UBigInt(x) => serde_json::json!(x),
            Float(x) => serde_json::json!(x),
            Double(x) => serde_json::json!(x),
            Decimal(x) => serde_json::json!(x.to_string()),
            Text(_) => serde_json::Value::String(v.as_str().unwrap().to_owned()),
            v => serde_json::Value::String(format!("{v:?}")),
        }
    }

    pub fn mssql_value_to_json(v: ColumnData<'static>) -> serde_json::Value {
        use ColumnData::*;
        match v {
            U8(x) => serde_json::json!(x),
            I16(x) => serde_json::json!(x),
            I32(x) => serde_json::json!(x),
            I64(x) => serde_json::json!(x),
            F32(x) => serde_json::json!(x),
            F64(x) => serde_json::json!(x),
            Bit(x) => serde_json::json!(x),
            String(x) => serde_json::json!(x),
            Guid(x) => serde_json::json!(x),
            Binary(x) => serde_json::json!(x),
            Numeric(x) => serde_json::json!(x.map(|x| mssql_decimal(x.value(), x.scale()))),
            Xml(x) => serde_json::json!(x.map(|x| x.to_string())),
            DateTime(x) => serde_json::json!(x.and_then(|x| {
                // 1/300 of a second, SQL Server shows them rounded to milliseconds
                let millis = (u64::from(x.seconds_fragments()) * 10 + 1) / 3;
                let date = mssql_date(1900, x.days().into())?;
                Some(format!("{date} {}", mssql_time(millis, 3)))
            })),
            SmallDateTime(x) => serde_json::json!(x.and_then(|x| {
                // despite the name these are the minutes since midnight
                let minutes = u64::from(x.seconds_fragments());
                let date = mssql_date(1900, x.days().into())?;
                Some(format!("{date} {}", mssql_time(minutes * 60, 0)))
            })),
            Time(x) => serde_json::json!(x.map(|x| mssql_time(x.increments(), x.scale()))),
            Date(x) => serde_json::json!(x.and_then(|x| mssql_date(1, x.days().into()))),
            DateTime2(x) => serde_json::json!(x.and_then(|x| {
                let date = mssql_date(1, x.date().days().into())?;
                let time = mssql_time(x.time().increments(), x.time().scale());
                Some(format!("{date} {time}"))
            })),
            DateTimeOffset(x) => serde_json::json!(x.and_then(|x| {
                // the date and the time are in UTC, SQL Server shows the local ones
                let (utc, offset) = (x.datetime2(), i64::from(x.offset()));
                let scale = utc.time().scale();
                let minute = 60 * 10i64.pow(scale.into());
                let day = 24 * 60 * minute;
                let local = utc.time().increments() as i64 + offset * minute;

                let date = mssql_date(1, i64::from(utc.date().days()) + local.div_euclid(day))?;
                let time = mssql_time(local.rem_euclid(day) as u64, scale);
                let sign = if offset < 0 { '-' } else { '+' };
                let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
                Some(format!("{date} {time} {sign}{hours:02}:{minutes:02}"))
            })),
        }
    }

    fn mssql_decimal(value: i128, scale: u8) -> String {
        let scale = scale as usize;
        let sign = if value < 0 { "-" } else { "" };
        let digits = format!("{:01$}", value.unsigned_abs(), scale + 1);
        let (int, frac) = digits.split_at(digits.len() - scale);
        let point = if scale == 0 { "" } else { "." };
        format!("{sign}{int}{point}{frac}")
    }

    fn mssql_date(first_year: i32, days: i64) -> Option<String> {
        let first_day = chrono::NaiveDate::from_ymd_opt(first_year, 1, 1)?;
        let date = first_day.checked_add_signed(chrono::TimeDelta::try_days(days)?)?;
        Some(date.to_string())
    }

    /// `increments` are units of 10^-`scale` seconds since midnight.
    fn mssql_time(increments: u64, scale: u8) -> String {
        let second = 10u64.pow(scale.into());
        let (s, frac) = (increments / second, increments % second);
        let time = format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
        if scale == 0 {
            time
        } else {
            format!("{time}.{frac:0width$}", width = scale as usize)
        }
    }
}

mod responses {
    use chrono::{DateTime, Utc};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize)]
    pub struct Overview {
        pub file_name: String,
        pub db_size: String,
        pub sqlite_version: Option<String>,
        pub created: Option<DateTime<Utc>>,
        pub modified: Option<DateTime<Utc>>,
        pub tables: i32,
        pub indexes: i32,
        pub triggers: i32,
        pub views: i32,
        pub row_counts: Vec<Count>,
        pub column_counts: Vec<Count>,
        pub index_counts: Vec<Count>,
    }

    #[derive(Serialize, Deserialize, clickhouse::Row, Debug)]
    pub struct Count {
        pub name: String,
        pub count: i32,
    }

    #[derive(Serialize)]
    pub struct Tables {
        pub tables: Vec<Count>,
        pub views: Vec<String>,
    }

    #[derive(Serialize)]
    pub struct Table {
        pub name: String,
        pub sql: Option<String>,
        pub row_count: i32,
        pub index_count: i32,
        pub column_count: i32,
        pub table_size: String,
    }

    #[derive(Serialize)]
    pub struct TableData {
        pub columns: Vec<String>,
        pub rows: Vec<Vec<serde_json::Value>>,
    }

    #[derive(Serialize)]
    pub struct TablesWithColumns {
        pub tables: Vec<TableWithColumns>,
    }

    #[derive(Serialize)]
    pub struct TableWithColumns {
        pub table_name: String,
        pub columns: Vec<String>,
    }

    #[derive(Serialize)]
    pub struct Query {
        pub columns: Vec<String>,
        pub rows: Vec<Vec<serde_json::Value>>,
    }

    #[derive(Serialize)]
    pub struct Metadata {
        pub version: String,
        pub can_shutdown: bool,
        pub can_logout: bool,
    }

    #[derive(Serialize)]
    pub struct Erd {
        pub tables: Vec<ErdTable>,
        pub relationships: Vec<ErdRelationship>,
    }

    #[derive(Serialize)]
    pub struct ErdTable {
        pub name: String,
        pub columns: Vec<ErdColumn>,
    }

    #[derive(Serialize)]
    pub struct ErdColumn {
        pub name: String,
        pub data_type: String,
        pub nullable: bool,
        pub is_primary_key: bool,
    }

    #[derive(Serialize)]
    pub struct ErdRelationship {
        pub from_table: String,
        pub from_column: String,
        pub to_table: String,
        pub to_column: String,
    }
}

mod handlers {
    use crate::helpers::with_state;
    use serde::Deserialize;
    use tokio::sync::mpsc;
    use warp::Filter;

    use crate::{Database, ROWS_PER_PAGE, rejections, responses::Metadata};

    pub fn same_site() -> impl Filter<Extract = (), Error = warp::Rejection> + Clone {
        warp::header::optional::<String>("sec-fetch-site")
            .and_then(|site: Option<String>| async move {
                if site.as_deref() == Some("cross-site") {
                    Err(warp::reject::custom(rejections::Forbidden))
                } else {
                    Ok(())
                }
            })
            .untuple_one()
    }

    pub fn json_content_type() -> impl Filter<Extract = (), Error = warp::Rejection> + Clone {
        warp::header::optional::<String>("content-type")
            .and_then(|content_type: Option<String>| async move {
                match content_type {
                    Some(ct)
                        if ct
                            .trim()
                            .to_ascii_lowercase()
                            .starts_with("application/json") =>
                    {
                        Ok(())
                    }
                    _ => Err(warp::reject::custom(rejections::UnsupportedMediaType)),
                }
            })
            .untuple_one()
    }

    pub fn routes(
        db: impl Database + 'static,
        no_shutdown: bool,
        can_logout: bool,
        shutdown_signal: mpsc::Sender<()>,
    ) -> impl Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
        let overview = warp::path::end()
            .and(warp::get())
            .and(with_state(&db))
            .and_then(overview);
        let tables = warp::path!("tables")
            .and(warp::get())
            .and(with_state(&db))
            .and_then(tables);
        let table = warp::path!("tables" / String)
            .and(warp::get())
            .and(with_state(&db))
            .and_then(table);
        let data = warp::path!("tables" / String / "data")
            .and(warp::get())
            .and(with_state(&db))
            .and(warp::query::<PageQuery>())
            .and_then(table_data);
        let autocomplete = warp::path!("autocomplete")
            .and(warp::get())
            .and(with_state(&db))
            .and_then(autocomplete);
        let query = warp::path!("query")
            .and(warp::post())
            .and(json_content_type())
            .and(with_state(&db))
            .and(warp::body::json::<QueryBody>())
            .and_then(query);
        let metadata = warp::get()
            .and(warp::path!("metadata"))
            .and(with_state(&no_shutdown))
            .and(with_state(&can_logout))
            .and_then(metadata);
        let shutdown = warp::path!("shutdown")
            .and(warp::post())
            .and(with_state(&shutdown_signal))
            .and(with_state(&no_shutdown))
            .and_then(shutdown);
        let erd = warp::path!("erd")
            .and(warp::get())
            .and(with_state(&db))
            .and_then(erd);

        same_site().and(
            overview
                .or(tables)
                .or(table)
                .or(autocomplete)
                .or(query)
                .or(data)
                .or(metadata)
                .or(shutdown)
                .or(erd),
        )
    }

    #[derive(Deserialize)]
    pub struct QueryBody {
        pub query: String,
    }

    #[derive(Deserialize)]
    pub struct PageQuery {
        pub page: Option<i32>,
    }

    async fn overview(db: impl Database) -> Result<impl warp::Reply, warp::Rejection> {
        let overview = db.overview().await.map_err(|e| {
            tracing::error!("error while getting database overview: {e}");
            warp::reject::custom(rejections::InternalServerError)
        })?;
        Ok(warp::reply::json(&overview))
    }

    async fn tables(db: impl Database) -> Result<impl warp::Reply, warp::Rejection> {
        let tables = db.tables().await.map_err(|e| {
            tracing::error!("error while getting tables: {e}");
            warp::reject::custom(rejections::InternalServerError)
        })?;
        Ok(warp::reply::json(&tables))
    }

    fn decode_name(name: &str) -> String {
        percent_encoding::percent_decode_str(name)
            .decode_utf8_lossy()
            .into_owned()
    }

    async fn table(name: String, db: impl Database) -> Result<impl warp::Reply, warp::Rejection> {
        let tables = db.table(decode_name(&name)).await.map_err(|e| {
            tracing::error!("error while getting table: {e}");
            warp::reject::custom(rejections::InternalServerError)
        })?;
        Ok(warp::reply::json(&tables))
    }

    async fn table_data(
        name: String,
        db: impl Database,
        data: PageQuery,
    ) -> Result<impl warp::Reply, warp::Rejection> {
        let page = data.page.unwrap_or(1).clamp(1, i32::MAX / ROWS_PER_PAGE);
        let data = db.table_data(decode_name(&name), page).await.map_err(|e| {
            tracing::error!("error while getting table: {e}");
            warp::reject::custom(rejections::InternalServerError)
        })?;
        Ok(warp::reply::json(&data))
    }

    async fn autocomplete(db: impl Database) -> Result<impl warp::Reply, warp::Rejection> {
        let data = db.tables_with_columns().await.map_err(|e| {
            tracing::error!("error while getting autocomplete data: {e}");
            warp::reject::custom(rejections::InternalServerError)
        })?;
        Ok(warp::reply::json(&data))
    }

    async fn query(
        db: impl Database,
        query: QueryBody,
    ) -> Result<impl warp::Reply, warp::Rejection> {
        tracing::info!(target: "sql_studio::query", "{}", query.query.trim());
        let started = std::time::Instant::now();
        let result = db.query(query.query).await.map_err(|e| {
            tracing::error!("error while running query: {e}");
            warp::reject::custom(rejections::InternalServerError)
        })?;
        tracing::info!(
            target: "sql_studio::query",
            "{} rows in {:?}",
            result.rows.len(),
            started.elapsed()
        );
        Ok(warp::reply::json(&result))
    }

    async fn metadata(
        no_shutdown: bool,
        can_logout: bool,
    ) -> Result<impl warp::Reply, warp::Rejection> {
        let version = Metadata {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            can_shutdown: !no_shutdown,
            can_logout,
        };

        Ok(warp::reply::json(&version))
    }

    async fn shutdown(
        shutdown_signal: mpsc::Sender<()>,
        no_shutdown: bool,
    ) -> Result<impl warp::Reply, warp::Rejection> {
        if !no_shutdown {
            let res = shutdown_signal.send(()).await;
            tracing::info!("sent shutdown signal: {res:?}");
        }
        Ok("")
    }

    async fn erd(db: impl Database) -> Result<impl warp::Reply, warp::Rejection> {
        let erd = db.erd().await.map_err(|e| {
            tracing::error!("error while getting ERD data: {e}");
            warp::reject::custom(rejections::InternalServerError)
        })?;
        Ok(warp::reply::json(&erd))
    }
}

mod auth {
    use std::{
        collections::HashMap,
        str::FromStr,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
    use serde::Deserialize;
    use subtle::ConstantTimeEq;
    use warp::{
        Filter,
        http::{StatusCode, header},
        reject::Rejection,
        reply::Reply,
    };

    use crate::{
        handlers::{json_content_type, same_site},
        helpers::with_state,
        rejections::{InternalServerError, Unauthorized},
    };

    const COOKIE: &str = "sql_studio_session";
    const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    const FAILED_LOGIN_DELAY: Duration = Duration::from_secs(1);

    #[derive(Debug, Clone, Deserialize)]
    pub struct Credentials {
        username: String,
        password: String,
    }

    impl Credentials {
        fn matches(&self, other: &Credentials) -> bool {
            let username = self.username.as_bytes().ct_eq(other.username.as_bytes());
            let password = self.password.as_bytes().ct_eq(other.password.as_bytes());
            (username & password).into()
        }
    }

    impl FromStr for Credentials {
        type Err = &'static str;

        fn from_str(value: &str) -> Result<Self, Self::Err> {
            let (username, password) = value
                .split_once(':')
                .ok_or("expected credentials in the form username:password")?;
            Ok(Credentials {
                username: username.to_owned(),
                password: password.to_owned(),
            })
        }
    }

    #[derive(Clone)]
    pub struct Auth {
        credentials: Credentials,
        sessions: Arc<Mutex<HashMap<String, Instant>>>,
        login_lock: Arc<tokio::sync::Mutex<()>>,
    }

    impl Auth {
        pub fn new(credentials: Credentials) -> Self {
            Self {
                credentials,
                sessions: Default::default(),
                login_lock: Default::default(),
            }
        }
    }

    pub fn routes(auth: Auth) -> impl Filter<Extract = (impl Reply,), Error = Rejection> + Clone {
        let login = warp::path!("login")
            .and(warp::post())
            .and(json_content_type())
            .and(with_state(&auth))
            .and(warp::header::optional::<String>("x-forwarded-proto"))
            .and(warp::body::json::<Credentials>())
            .and_then(login);
        let logout = warp::path!("logout")
            .and(warp::post())
            .and(with_state(&auth))
            .and(warp::cookie::optional::<String>(COOKIE))
            .map(logout);

        same_site().and(login.or(logout))
    }

    pub fn session(auth: Auth) -> impl Filter<Extract = (), Error = Rejection> + Clone {
        warp::cookie::optional::<String>(COOKIE)
            .and(with_state(&auth))
            .and_then(check_session)
            .untuple_one()
    }

    async fn check_session(token: Option<String>, auth: Auth) -> Result<(), Rejection> {
        let sessions = auth.sessions.lock().unwrap();
        match token.and_then(|token| sessions.get(&token)) {
            Some(expires) if *expires > Instant::now() => Ok(()),
            _ => Err(warp::reject::custom(Unauthorized)),
        }
    }

    async fn login(
        auth: Auth,
        forwarded_proto: Option<String>,
        given: Credentials,
    ) -> Result<impl Reply, Rejection> {
        // Holding the lock through the delay lets only one password be tried per second.
        let _attempt = auth.login_lock.lock().await;
        if !auth.credentials.matches(&given) {
            tokio::time::sleep(FAILED_LOGIN_DELAY).await;
            return Err(warp::reject::custom(Unauthorized));
        }

        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|e| {
            tracing::error!("error while generating a session token: {e}");
            warp::reject::custom(InternalServerError)
        })?;
        let token = BASE64_URL_SAFE_NO_PAD.encode(bytes);

        let now = Instant::now();
        let mut sessions = auth.sessions.lock().unwrap();
        sessions.retain(|_, expires| *expires > now);
        sessions.insert(token.clone(), now + SESSION_TTL);

        let secure = if forwarded_proto.as_deref() == Some("https") {
            "; Secure"
        } else {
            ""
        };
        Ok(warp::reply::with_header(
            StatusCode::NO_CONTENT,
            header::SET_COOKIE,
            format!(
                "{COOKIE}={token}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict{secure}",
                SESSION_TTL.as_secs()
            ),
        ))
    }

    fn logout(auth: Auth, token: Option<String>) -> impl Reply {
        if let Some(token) = token {
            auth.sessions.lock().unwrap().remove(&token);
        }

        warp::reply::with_header(
            StatusCode::NO_CONTENT,
            header::SET_COOKIE,
            format!("{COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict"),
        )
    }
}

mod rejections {
    use std::convert::Infallible;

    use warp::{
        http::StatusCode,
        reject::{Reject, Rejection},
        reply::Reply,
    };

    macro_rules! rejects {
        ($($name:ident),*) => {
            $(
                #[derive(Debug)]
                pub struct $name;

                impl Reject for $name {}
            )*
        };
    }

    rejects!(
        InternalServerError,
        Forbidden,
        UnsupportedMediaType,
        Unauthorized
    );

    pub async fn handle_rejection(err: Rejection) -> Result<impl Reply, Infallible> {
        let code;
        let message;

        if err.is_not_found() {
            code = StatusCode::NOT_FOUND;
            message = "NOT_FOUND";
        } else if err
            .find::<warp::filters::body::BodyDeserializeError>()
            .is_some()
            || err.find::<warp::reject::InvalidQuery>().is_some()
        {
            code = StatusCode::BAD_REQUEST;
            message = "BAD_REQUEST";
        } else if let Some(InternalServerError) = err.find() {
            code = StatusCode::INTERNAL_SERVER_ERROR;
            message = "INTERNAL_SERVER_ERROR";
        } else if let Some(Forbidden) = err.find() {
            code = StatusCode::FORBIDDEN;
            message = "FORBIDDEN";
        } else if let Some(Unauthorized) = err.find() {
            code = StatusCode::UNAUTHORIZED;
            message = "UNAUTHORIZED";
        } else if err.find::<UnsupportedMediaType>().is_some()
            || err.find::<warp::reject::UnsupportedMediaType>().is_some()
        {
            code = StatusCode::UNSUPPORTED_MEDIA_TYPE;
            message = "UNSUPPORTED_MEDIA_TYPE";
        } else if err.find::<warp::reject::MethodNotAllowed>().is_some() {
            code = StatusCode::METHOD_NOT_ALLOWED;
            message = "METHOD_NOT_ALLOWED";
        } else if err
            .find::<warp::reject::InvalidHeader>()
            .is_some_and(|e| e.name() == warp::http::header::COOKIE)
        {
            code = StatusCode::BAD_REQUEST;
            message = "COOKIE_NOT_AVAILABLE";
        } else {
            tracing::error!("unhandled rejection: {:?}", err);
            code = StatusCode::INTERNAL_SERVER_ERROR;
            message = "UNHANDLED_REJECTION";
        }

        Ok(warp::reply::with_status(message, code))
    }
}
