# HangGangView

타르코프 등 1~4인 스쿼드 전용 초경량 Windows 네이티브 화면공유 앱입니다.

- **서버비 0원 (`iroh` P2P QUIC)** — 포트포워딩·VPS 없이 초대 코드 복사/붙여넣기만으로 최대 4인 풀메시 직결
- **Windows 영상 처리** — WGC로 창을 캡처하고 D3D11과 Media Foundation으로 영상을 변환·인코딩합니다. GPU 변환이 지원되지 않으면 CPU 변환을 사용합니다.
- **게임 소리만 깔끔하게 전달** — Windows WASAPI Process Loopback으로 선택한 게임 프로세스 오디오만 캡처 (디스코드 음성 에코 방지)
- **화면 보기** — 투명한 WebView2 UI에서 자동 분할, 4분할, 스포트라이트와 미니 PIP를 선택할 수 있습니다.

## 빠른 사용법

1. GitHub Actions(`Build Windows Release`) 아티팩트에서 `HangGangView.exe` 다운로드 (설치 불필요)
2. 실행 후 닉네임 입력 → 방장은 **방 만들기**, 팀원은 **초대 코드 붙여넣기 → 입장**
3. 하단 독에서 공유할 게임 창 선택 후 **`F9`** (또는 **공유 시작**)
4. 제목 표시줄의 이름이나 타일을 클릭해 화면을 전환하세요. 확대된 영상을 더블클릭하거나 마우스 뒤로 버튼을 누르면 전체 보기로 돌아갑니다.
5. 하단 **보기**에서 배치, 2인 분할 방향, 원본 맞춤 또는 칸 채우기를 선택하세요. **그리드에 내 화면 포함**을 켜면 팀원 세 명과 내 화면을 함께 볼 수 있습니다.
6. 2인 자동 분할이나 스포트라이트의 경계선을 드래그해 크기를 조절하세요. 경계선을 더블클릭하면 기본 비율로 돌아갑니다.

| 키 | 동작 |
| --- | --- |
| 1~4 | 해당 화면 선택 또는 다시 눌러 전체 보기 |
| ← / → | 이전 화면 또는 다음 화면 |
| 0 / Esc | 전체 보기 |
| M | 팀원 전체 음소거 또는 해제 |
| H | HUD 최소화 또는 복원 |
| F9 / F10 / F11 | 공유 전환 / 미니 PIP 전환 / 최대화 또는 복원 |

## 빌드 (Windows)

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release -p hanggang-app
```

빌드한 파일은 `target\release\HangGangView.exe`에 있습니다.

## UI 확인

브라우저에서 `crates/hanggang-app/ui/index.html`을 열면 상단 데모 버튼으로 각 레이아웃을 확인할 수 있습니다. Node.js 22.12 이상과 jsdom 27을 사용할 수 있는 환경에서 `node crates/hanggang-app/tests/viewer.cjs`로 화면 전환과 IPC 동작을 검사합니다.
