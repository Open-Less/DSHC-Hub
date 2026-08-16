//! 应用层：服务、repository seam、聚合与同步编排（文档 §7 / §9 / §10.1 / §10.2）。

pub mod aggregation_service;
pub mod catalog_service;
pub mod github_gateway;
pub mod repository;
pub mod submission_service;
pub mod sync_service;
pub mod time;

pub use repository::CatalogRepository;
