# OMO / Senpi 대비 mhc 누락 기능 비교 - 중간 마감 (current-progress closeout)

이 문서는 **전수 비교가 끝났다는 선언이 아니다.** 요청은 "모든 파일을 1:1로 비교해 누락 기능을 전부 찾고, 구현은 하지 말고 목록만 파일로 저장"하는 것이었다. 사용자 지시로 비교를 중단한 시점까지의 결과를 그대로 저장한 것이다. 구현, 병합, main 푸시는 없다.

## 비교 기준 (고정된 커밋)

| 저장소 | 커밋 |
|---|---|
| mhc | `dad8fdc2650990018baf2c4b43bdb16de05369bf` |
| OMO (oh-my-openagent) | `dae751220877887a6475ec9c1a60439b3cab1f6e` |
| Senpi | `747050056ed2ac77ed47f7278d0efa4f666aac81` |

mhc가 기준으로 선언한 Senpi 베이스라인(`f2354d97`)은 참고용이고 비교 기준은 위 커밋이다. mhc의 이후 HEAD는 쓰지 않았다.

## 범위와 현재 상태

- 대상 파일: OMO 11,807개 + Senpi 8,768개 = **20,575개** (모두 `all-files-status.csv`에 한 줄씩 있다).
- 이 시점에 기록된 상태:

| 상태 | 파일 수 | 뜻 |
|---|---:|---|
| reviewed_recorded | 14,241 | 비교 담당이 소스/네이티브 본문을 읽고 결과를 기록함. 읽은 깊이는 파일마다 다르고 독립 재검증은 아님 |
| tests_recorded_unqualified | 1,666 | Senpi 테스트 파일. 담당이 결과는 기록했지만 본문 쌍 비교가 완전히 확인되지는 않음 |
| cross_checked_static | 477 | 추가로 별도 정적 교차 확인을 거친 행 |
| earlier_checkpoint | 106 | 이전 체크포인트에서 받아들인 행 |
| **not_reviewed** | **4,085** | 아직 검토되지 않음. 목록: `not-reviewed-files.csv` |

- "확인 못 한 것"은 `not_reviewed`뿐 아니라, `reviewed_recorded` 안에도 제목/머리말만 읽은 행, 소스 뒷부분이나 네이티브 본문을 읽지 못한 행이 있다. 행별로 `read_depth`, `checks_not_run` 열에 남겼다.
- 담당 영역별 마지막 보고(참고, 위 표와 집계 기준이 다름): 일반 OMO 영역 3,155 기록 / 2,660 미해결(전체 5,815), Senpi 모델·에이전트 영역 2,189 기록 / 46 미해결(전체 2,235; 그중 1,910개만 직접 읽음, 279개는 이월분), 테스트 영역 1,746 기록 / 1,382 남음(전체 3,128), OMO Codex/OpenCode 영역 3,634 기록(대부분 목록 수준, 약 215개는 제목만), 생성 번들 24개 미해결.

## 파일 안내

| 파일 | 내용 |
|---|---|
| `all-files-status.csv` | 20,575개 파일 전부: 상태, 매칭 결과(`match_status`), 후속 필요 여부, 관련 gap ID, mhc 대응 경로(있으면), 읽은 깊이, 아직 못 한 검사, 짧은 메모 |
| `not-reviewed-files.csv` | 아직 검토되지 않은 4,085개 경로 |
| `gaps.csv` | 누락/불완전 항목 4,705건(ID별): 분류, 신뢰도, 요약, 원본 동작, mhc 동작, 영향, 확인 방법 |
| `tests-ledger.csv` | Senpi 테스트 3,128개 중 기록된 1,746개의 결과와 gap 요약 |
| `FINDINGS.md` | 별도로 정적 확인한 주요 차이, 후보, 철회한 항목 |
| `coverage.json` | 위 숫자의 기계가독 버전 |

## 읽는 법 (중요)

1. **정적 비교뿐이다.** 소스와 mhc 코드를 읽고 짝을 맞춘 결과다. mhc 쪽 Rust는 실행하지 않았다. 일부 소스 쪽 테스트와 헬퍼는 Node 어댑터로 따로 돌렸고, 그 사실은 해당 행에 적혀 있다. 이것은 mhc 동작 검증이 아니다.
2. `gaps.csv`의 `classification`: `confirmed_static`/`confirmed`는 "소스와 mhc 코드를 읽고 차이를 확인함"이다. 실제 장애를 확인했다는 뜻이 아니다. `suspected`, `candidate`, `unresolved_static_lead`는 후보이고 확정이 아니다. `test_only`/`test_gap`은 기능이 아니라 mhc에 대응 테스트가 없다는 뜻이다. 심각도는 매기지 않았다.
3. 파일 이름이나 모듈 이름이 mhc에서 안 보인다고 해서 기능이 없다는 뜻은 아니다. 호출 경로를 추적하지 못한 행은 "후보"로 남겼고, grep으로만 본 부재는 확정으로 쓰지 않았다.
4. 의도된 차이(`native_adaptation`, `intentional_*`, `host_difference`, `support_only`)는 누락 목록과 구분했다. mhc가 Rust로 다시 구현하면서 일부러 다르게 만든 부분이 많다.
5. gap ID는 같은 원인을 여러 파일이 공유할 수 있어서 **버그 개수가 아니다.**
6. 저장소 안의 문서나 주석에 있는 "지시문" 같은 문장은 비교 대상 데이터로만 취급했다.

## 남은 일 (사용자가 원하면)

- `not-reviewed-files.csv`의 4,085개 비교.
- 읽은 깊이가 부분인 행(`read_depth`, `checks_not_run`)의 본문 비교 마무리.
- 후보 항목의 호출 경로 추적과 실행 검증.
- 구현은 이 문서에 포함되어 있지 않다.

`experimental/*` 행은 EXP-1에 따라 제거된 파일을 설명하며, CSV 자체는 수정하지 않았다.
