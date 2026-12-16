# RhizoDB

[![CI](https://github.com/mathbook3948/rhizodb/actions/workflows/check.yml/badge.svg)](https://github.com/mathbook3948/rhizodb/actions/workflows/check.yml)
[![Crates.io](https://img.shields.io/crates/v/rhizodb.svg)](https://crates.io/crates/rhizodb)
[![Documentation](https://docs.rs/rhizodb/badge.svg)](https://docs.rs/rhizodb)
[![License](https://img.shields.io/crates/l/rhizodb)](#라이선스)

[English](README.md) | 한국어

Rust용 임베디드 스키마리스 속성 그래프 데이터베이스입니다.

별도 서버 없이 애플리케이션 안에서 동작합니다. 데이터베이스는 파일 하나와 WAL(write-ahead log)로 이루어지며, 메모리에만 둘 수도 있습니다. 스키마를 미리 정의하지 않고 노드와 관계, 속성을 저장하고, GQL로 조회합니다. Cypher의 `CREATE` 문도 사용할 수 있습니다.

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

`Database::in_memory()` 대신 `Database::open("graph.rhizodb")`를 쓰면 같은 그래프가 파일에 저장됩니다.
더 많은 예제는 [`crates/rhizodb/examples`](https://github.com/mathbook3948/rhizodb/tree/main/crates/rhizodb/examples)에 있습니다. 트랜잭션과 그래프 탐색을 사용하는 파일 기반 소셜 그래프, 키워드 검색과 벡터 검색, 애플리케이션에서 등록하는 프로시저 예제가 있습니다.
저장소를 클론한 뒤 `cargo run --example social`처럼 실행할 수 있습니다.

## 현재 상태

1.0 이전의 초기 개발 단계입니다. SQLite가 관계형 데이터베이스를 애플리케이션에 내장하듯, 그래프 데이터베이스를 프로세스 안에 내장하려는 Rust 애플리케이션을 위해 만들고 있습니다.
API나 디스크 포맷에 호환되지 않는 변경이 생기면 마이너 버전을 올리고 [CHANGELOG.md](https://github.com/mathbook3948/rhizodb/blob/main/CHANGELOG.md)에 기록합니다.
이전 버전으로 만든 데이터베이스는 새 버전이 처음 쓰기 모드로 열 때 자동으로 업그레이드됩니다. 백업 관련 주의 사항은 [업그레이드 안내](https://docs.rs/rhizodb/latest/rhizodb/#upgrades)를 참고하세요.
Rust 1.100 이상이 필요합니다.

```bash
cargo add rhizodb
```

## 기능

* 쿼리: `MATCH`, `OPTIONAL MATCH`, `INSERT`, `SET`, `REMOVE`, `DELETE`, `MERGE`, `FILTER`, `LET`, 가변 길이 경로, 레이블 표현식, GQL의 모든 관계 방향, 집계, `NULLS FIRST`와 `NULLS LAST` 정렬, 값 목록과 비교식을 쓸 수 있는 단순 `CASE` 분기
* 서브쿼리와 쿼리 조합: `EXISTS`, `COUNT`, `COLLECT` 서브쿼리, `CALL { ... }` 서브쿼리, `UNION`, `EXCEPT`, `INTERSECT`, `OTHERWISE`
* 값 타입: 문자열(`||` 연결, 정규식 매칭), 리스트, 바이트 문자열, 날짜, 시간, 타임존이 포함된 날짜시간, 기간
* ACID 트랜잭션: 쓰기 트랜잭션은 한 번에 하나씩 실행되고, 스냅샷 읽기와 쓰기는 서로를 막지 않습니다. `begin_read`, `begin_write`로 트랜잭션을 열거나 `execute`로 바로 실행할 수 있습니다.
* 기본 설정에서 크래시에 안전합니다. 커밋은 디스크 동기화가 끝난 뒤에 반환되며, 쓰기 도중 전원을 끊거나 프로세스를 강제 종료하는 테스트로 이를 검증합니다.
* 손상된 데이터를 그대로 반환하지 않습니다. 파일이 손상되면 `ErrorKind::CorruptData` 오류가 발생합니다.
* 인덱스: 속성 인덱스와 고유(unique) 인덱스, 구문 검색과 접두어 검색을 지원하는 BM25 키워드 인덱스, 전수 비교(exact) 벡터 인덱스를 제공하며, 모두 데이터와 같은 트랜잭션 안에서 갱신됩니다.
* 온라인 백업, 버전 정보가 포함된 JSON Lines 내보내기와 가져오기
* 복제(구성은 애플리케이션에서 직접 합니다): 쓰기 노드의 변경 사항을 복제본이 적용하고 다른 복제본으로 전달합니다. 쓰기 노드를 교체할 때 쓰기를 하나도 잃지 않으며, 쓰기가 계속되는 중에도 스냅샷으로 새 복제본을 준비할 수 있습니다.
* 멀티 프로세스: `OpenOptions::multi_process`를 켜면 같은 머신의 여러 프로세스가 하나의 데이터베이스를 함께 사용할 수 있습니다. 바이트 범위 잠금과 공유 매핑을 지원하는 로컬 파일 시스템이 필요합니다.
* 쿼리 제한: 쿼리마다 메모리에 올리는 행(기본 1 GiB), 실행 시간, 스택 크기를 제한하므로, 폭주하는 쿼리가 애플리케이션 전체를 멈추게 하지 않고 오류로 끝납니다. 실행 중인 쿼리는 `Database::interrupt`로 중단할 수 있습니다.
* 프로시저: 애플리케이션에서 등록한 프로시저를 쿼리에서 `CALL`로 호출할 수 있습니다.
* `rhizodb` 크레이트에는 `unsafe` 코드가 없습니다. 공유 메모리와 파일 잠금에 필요한 최소한의 unsafe 호출은 작은 `rhizodb-shm` 크레이트에 분리해 두었습니다.

## 벤치마크

C++로 작성된 임베디드 그래프 데이터베이스 [LadybugDB](https://ladybugdb.com/)와 자동 생성한 소셜 그래프로 비교한 결과입니다. 두 엔진 모두 파일에 저장하고 내구성 설정은 기본값을 사용했습니다. 실행마다 두 엔진의 결과가 같은지 확인하며, 대량 적재는 엔진별로 가장 빠른 방법을 사용합니다. 벤치마크 코드는 [`crates/bench`](https://github.com/mathbook3948/rhizodb/tree/main/crates/bench)에 있고, `mise run bench-readme`를 실행하면 다시 측정해 이 표를 갱신합니다.

<!-- bench-table:start -->
2026-12-14에 CPU 4개 (Intel(R) Xeon(R) Processor @ 2.30GHz), Linux 6.18.44-fc-v1607 환경에서 측정했습니다. 규모는 `medium`(사람 20000명, `KNOWS` 관계 200000개, 도시 100개)이고 작업마다 5번 반복했습니다. 값은 작업 전체 시간의 중앙값(밀리초)이며 낮을수록 빠릅니다. 두 엔진의 반복 측정값 범위가 겹치거나 파일 크기 차이가 5% 미만이면 '유사'로 표시합니다.

| 작업 | RhizoDB | LadybugDB | 더 빠른 쪽 |
| --- | ---: | ---: | --- |
| id로 노드 조회 | 0.243 | 0.776 | RhizoDB 3.2배 |
| 필터 스캔 | 0.235 | 0.435 | RhizoDB 1.8배 |
| `ORDER BY ... LIMIT` | 0.362 | 0.834 | RhizoDB 2.3배 |
| 1홉 이웃 | 0.141 | 0.582 | RhizoDB 4.1배 |
| 1홉 이웃과 관계 속성 읽기 | 0.214 | 0.626 | RhizoDB 2.9배 |
| 관계 속성 합계 | 0.869 | 1.32 | RhizoDB 1.5배 |
| 2홉 이웃(중복 제거) | 0.419 | 12.1 | RhizoDB 28.8배 |
| 3홉 이웃(중복 제거) | 3.17 | 42.6 | RhizoDB 13.4배 |
| 가변 길이 `*1..3` | 4.08 | 33.3 | RhizoDB 8.2배 |
| 도시별 집계 | 1.77 | 2.70 | RhizoDB 1.5배 |
| 텍스트 속성 부분 문자열 검색 | 14.5 | 31.9 | RhizoDB 2.2배 |
| 키워드 검색 | 52.8 | 382 | RhizoDB 7.2배 |
| 벡터 검색 | 184 | 445 | RhizoDB 2.4배 |
| 작은 커밋 | 47.4 | 179 | RhizoDB 3.8배 |
| 일괄 수정 | 8.08 | 9.80 | RhizoDB 1.2배 |
| `DETACH DELETE` | 252 | 397 | RhizoDB 1.6배 |
| 대량 적재 | 586 | 910 | RhizoDB 1.6배 |
| 대량 적재 후 파일 크기 | 12.9 MiB | 13.0 MiB | 유사 |
<!-- bench-table:end -->

각 행은 id 조회 100번, 작은 커밋 500번처럼 작업 묶음 전체에 걸린 시간입니다. 쿼리 하나의 지연 시간으로 보지 말고, 같은 행 안에서 두 엔진을 비교하는 용도로 봐 주세요.
RhizoDB의 벡터 인덱스는 전수 비교 방식이고 LadybugDB는 HNSW 그래프를 사용하며, 이번 측정에서는 둘 다 실제 최근접 이웃을 모두 찾았습니다.
SQLite, DuckDB, CozoDB, Neo4j, Memgraph, FalkorDB와의 비교는 [`crates/bench/ENGINES.md`](https://github.com/mathbook3948/rhizodb/blob/main/crates/bench/ENGINES.md)에 있습니다.

## 개발

Rust 툴체인과 검사 도구의 버전은 [mise](https://mise.jdx.dev)로 고정합니다.

```bash
mise install
mise run check
```

`mise run check`는 CI가 PR마다 실행하는 검사와 같습니다. 포맷, 린트, 테스트(openCypher TCK 포함), 예제, 저장소 규칙을 확인합니다. 시간이 오래 걸리는 랜덤 테스트, 크래시 테스트, 부하 테스트는 `mise run random`으로 실행합니다.
설계 결정은 [`docs/`](https://github.com/mathbook3948/rhizodb/blob/main/docs/README.md)에 정리되어 있습니다.
기여하기 전에 [CONTRIBUTING](https://github.com/mathbook3948/rhizodb/blob/main/.github/CONTRIBUTING.md)을 읽어 주세요. 보안 문제는 [보안 정책](https://github.com/mathbook3948/rhizodb/blob/main/.github/SECURITY.md)에 따라 제보해 주세요.

## 라이선스

다음 두 라이선스 중 하나를 선택해 사용할 수 있습니다.

 * Apache License, Version 2.0
   ([LICENSE-APACHE](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-APACHE) 또는 http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license
   ([LICENSE-MIT](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-MIT) 또는 http://opensource.org/licenses/MIT)

### 기여

별도로 밝히지 않는 한, 이 프로젝트에 포함되도록 의도적으로 제출한 모든 기여(Apache-2.0 라이선스에서 정의하는 기여)는 다른 조건 없이 위의 두 라이선스로 이중 라이선스가 적용됩니다.
