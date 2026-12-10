# RhizoDB

[![CI](https://github.com/mathbook3948/rhizodb/actions/workflows/check.yml/badge.svg)](https://github.com/mathbook3948/rhizodb/actions/workflows/check.yml)
[![Crates.io](https://img.shields.io/crates/v/rhizodb.svg)](https://crates.io/crates/rhizodb)
[![Documentation](https://docs.rs/rhizodb/badge.svg)](https://docs.rs/rhizodb)
[![License](https://img.shields.io/crates/l/rhizodb)](#라이선스)

[English](README.md) | 한국어

Rust 프로그램에 내장해 쓰는 스키마리스 속성 그래프 데이터베이스입니다. 쿼리는 GQL로 합니다.

따로 띄울 서버 없이 프로그램 안에서 돌아갑니다. 데이터베이스는 파일 하나와 WAL(write-ahead log)이면 되고, 메모리에만 둘 수도 있습니다. 스키마를 미리 정하지 않고 노드, 관계, 속성을 저장하며, 표준 그래프 쿼리 언어인 ISO GQL로 조회합니다. Cypher의 `CREATE`도 쓸 수 있습니다.

```rust
use rhizodb::Database;
use rhizodb::Parameters;
use rhizodb::Value;

fn main() -> Result<(), rhizodb::Error> {
    let db = Database::in_memory()?;
    db.execute(
        "INSERT (:Person {name: 'Ada'})-[:KNOWS]->(:Person {name: 'Grace'})",
        &Parameters::new(),
    )?;

    let result = db.execute(
        "MATCH (a:Person {name: $name})-[:KNOWS]->(b) RETURN b.name AS friend",
        &Parameters::from([("name", "Ada")]),
    )?;
    assert_eq!(result.columns(), ["friend"]);
    assert_eq!(result.rows(), [vec![Value::from("Grace")]]);
    Ok(())
}
```

`Database::in_memory()` 대신 `Database::open("graph.rhizodb")`로 열면 같은 그래프를 파일에 저장합니다.
[`crates/rhizodb/examples`](https://github.com/mathbook3948/rhizodb/tree/main/crates/rhizodb/examples)에 예제가 더 있습니다. 트랜잭션과 탐색을 쓰는 파일 기반 소셜 그래프, 키워드 검색과 벡터 검색, 프로그램이 등록하는 프로시저를 다룹니다.
저장소를 클론한 뒤 `cargo run --example social`처럼 실행해 보세요.

## 현재 상태

1.0 이전의 초기 개발 단계입니다. 그래프판 SQLite라고 생각하면 됩니다. 그래프 저장소를 프로세스 안에 두고 싶은 Rust 프로그램을 위해 만들고 있습니다.
API나 디스크 포맷이 호환되지 않게 바뀌면 마이너 버전을 올리고 [CHANGELOG.md](https://github.com/mathbook3948/rhizodb/blob/main/CHANGELOG.md)에 적습니다.
이전 버전이 만든 데이터베이스는 새 버전이 처음 쓰기용으로 열 때 그 자리에서 업그레이드됩니다. 백업에 주는 영향은 [업그레이드 안내](https://docs.rs/rhizodb/latest/rhizodb/#upgrades)를 참고하세요.
Rust 1.100 이상이 필요합니다.

```bash
cargo add rhizodb
```

## 기능

* GQL 쿼리: `MATCH`, `OPTIONAL MATCH`, `INSERT`, `SET`, `REMOVE`, `DELETE`, `MERGE`, `FILTER`, `LET`, 가변 길이 경로, 레이블 표현식, GQL의 모든 관계 방향, 집계, `NULLS FIRST`와 `NULLS LAST` 정렬, 값 목록과 비교식을 쓸 수 있는 단순 `CASE` 분기
* 서브쿼리와 쿼리 조합: `EXISTS`, `COUNT`, `COLLECT` 서브쿼리, `CALL { ... }` 서브쿼리, `UNION`, `EXCEPT`, `INTERSECT`, `OTHERWISE`
* 값 타입: 문자열(`||` 연결, 정규식 매칭), 리스트, 바이트 문자열, 날짜, 시간, 타임존이 포함된 날짜시간, 기간
* ACID 트랜잭션: 쓰기는 한 번에 하나씩이고, 스냅샷 읽기와 쓰기는 서로 막지 않습니다. `begin_read`, `begin_write`로 트랜잭션을 열거나 `execute`로 한 번에 실행합니다.
* 기본으로 크래시에 안전합니다. 커밋은 디스크에 기록된 뒤에야 돌아오고, 쓰는 도중 전원을 끊거나 프로세스를 죽이는 테스트로 이를 확인합니다.
* 손상된 데이터를 돌려주지 않습니다. 손상된 파일은 `ErrorKind::CorruptData`로 실패합니다.
* 인덱스: 속성 인덱스, 구문과 접두어 검색이 되는 BM25 키워드 인덱스, 전수 비교(exact) 벡터 인덱스가 있고, 모두 데이터와 같은 트랜잭션에서 갱신됩니다.
* 온라인 백업과, 버전이 붙은 JSON Lines 내보내기와 가져오기
* 복제(구성은 프로그램이 직접 합니다): 쓰기 노드 하나의 변경을 복제본이 적용하고 다시 전달합니다. 쓰기를 하나도 잃지 않고 쓰기 노드를 넘길 수 있고, 쓰기가 이어지는 중에도 새 복제본을 채울 수 있습니다.
* `OpenOptions::multi_process`로 켜면 한 머신의 여러 프로세스가 데이터베이스 하나를 함께 씁니다. 바이트 범위 잠금과 공유 매핑을 지원하는 로컬 파일 시스템이 필요합니다.
* 쿼리마다 메모리에 붙잡아 두는 행(기본 1 GiB), 실행 시간, 스택에 한도가 있어서, 폭주한 쿼리는 프로그램을 쓰러뜨리지 않고 오류로 끝납니다. `Database::interrupt`로 실행 중인 쿼리를 멈출 수도 있습니다.
* 프로그램이 등록한 프로시저를 쿼리에서 `CALL`로 부릅니다.
* `rhizodb` 크레이트에는 `unsafe` 코드가 없습니다. 공유 메모리와 파일 잠금에 필요한 몇 안 되는 unsafe 호출은 작은 `rhizodb-shm` 크레이트에 모아 두었습니다.

## 벤치마크

C++로 만든 임베디드 그래프 데이터베이스 [LadybugDB](https://ladybugdb.com/)와 생성한 소셜 그래프로 비교했습니다. 두 엔진 모두 파일에 저장하고 내구성 설정은 기본값이며, 실행마다 두 엔진의 결과가 같은지 확인하고, 대량 적재는 엔진마다 가장 빠른 방법을 씁니다. 작업 목록은 [`crates/bench`](https://github.com/mathbook3948/rhizodb/tree/main/crates/bench)에 있고, `mise run bench-readme`로 다시 측정해 표를 갱신합니다.

<!-- bench-table:start -->
2026-12-01에 CPU 8개 (Apple M1), Darwin 27.2.0 환경에서 측정했습니다. 규모는 `medium`(사람 20000명, `KNOWS` 관계 200000개, 도시 100개)이고 작업마다 5번 반복했습니다. 값은 작업 전체 시간의 중앙값(밀리초)이며 낮을수록 빠릅니다. 두 엔진의 반복 측정값 범위가 겹치거나 파일 크기 차이가 5% 미만이면 '유사'로 표시합니다.

| 작업 | RhizoDB | LadybugDB | 더 빠른 쪽 |
| --- | ---: | ---: | --- |
| id로 노드 조회 | 0.401 | 0.703 | RhizoDB 1.8배 |
| 필터 스캔 | 0.349 | 0.390 | 유사 |
| `ORDER BY ... LIMIT` | 0.561 | 0.963 | 유사 |
| 1홉 이웃 | 0.229 | 0.369 | RhizoDB 1.6배 |
| 1홉 이웃과 관계 속성 읽기 | 0.318 | 0.400 | RhizoDB 1.3배 |
| 관계 속성 합계 | 0.470 | 0.766 | RhizoDB 1.6배 |
| 2홉 이웃(중복 제거) | 0.593 | 4.20 | RhizoDB 7.1배 |
| 3홉 이웃(중복 제거) | 3.90 | 20.5 | RhizoDB 5.3배 |
| 가변 길이 `*1..3` | 4.24 | 15.4 | RhizoDB 3.6배 |
| 도시별 집계 | 1.38 | 1.84 | RhizoDB 1.3배 |
| 텍스트 속성 부분 문자열 검색 | 10.9 | 20.9 | RhizoDB 1.9배 |
| 키워드 검색 | 43.2 | 173 | RhizoDB 4.0배 |
| 벡터 검색 | 164 | 291 | RhizoDB 1.8배 |
| 작은 커밋 | 1977 | 2204 | RhizoDB 1.1배 |
| 일괄 수정 | 23.5 | 52.7 | RhizoDB 2.2배 |
| `DETACH DELETE` | 217 | 357 | RhizoDB 1.6배 |
| 대량 적재 | 408 | 945 | RhizoDB 2.3배 |
| 대량 적재 후 파일 크기 | 12.9 MiB | 13.0 MiB | 유사 |
<!-- bench-table:end -->

각 행은 id 조회 100번, 작은 커밋 500번처럼 묶음 전체의 시간입니다. 쿼리 하나의 지연 시간이 아니니 같은 행 안에서만 비교하세요.
RhizoDB의 벡터 인덱스는 전수 비교, LadybugDB는 HNSW 그래프이고, 이번 측정에서는 둘 다 실제 최근접 이웃을 모두 찾았습니다.
SQLite, DuckDB, CozoDB, Neo4j, Memgraph, FalkorDB와의 비교는 [`crates/bench/ENGINES.md`](https://github.com/mathbook3948/rhizodb/blob/main/crates/bench/ENGINES.md)에 있습니다.

## 개발

Rust 툴체인과 검사 도구의 버전은 [mise](https://mise.jdx.dev)로 고정합니다.

```bash
mise install
mise run check
```

`mise run check`는 CI가 PR마다 돌리는 검사와 같습니다. 포맷, 린트, 테스트(openCypher TCK 포함), 예제, 저장소 규칙을 확인합니다. 더 오래 걸리는 랜덤, 크래시, 부하 테스트는 `mise run random`으로 돌립니다.
설계 결정은 [`docs/`](https://github.com/mathbook3948/rhizodb/blob/main/docs/README.md)에 있습니다.
기여 방법은 [CONTRIBUTING](https://github.com/mathbook3948/rhizodb/blob/main/.github/CONTRIBUTING.md)을, 보안 문제 제보는 [보안 정책](https://github.com/mathbook3948/rhizodb/blob/main/.github/SECURITY.md)을 참고하세요.

## 라이선스

다음 두 라이선스 중 원하는 쪽을 골라 쓸 수 있습니다.

 * Apache License, Version 2.0
   ([LICENSE-APACHE](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-APACHE) 또는 http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license
   ([LICENSE-MIT](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-MIT) 또는 http://opensource.org/licenses/MIT)

### 기여

별도로 밝히지 않는 한, 이 프로젝트에 포함되도록 의도적으로 제출한 모든 기여(Apache-2.0 라이선스에서 정의하는 기여)는 다른 조건 없이 위의 두 라이선스로 이중 라이선스가 적용됩니다.
