# HangGangView

타르코프 등 1~4인 스쿼드 전용 초경량 Windows 네이티브 화면공유 앱입니다.

- **서버비 0원 (`iroh` P2P QUIC)**: 포트포워딩·VPS 없이 초대 코드 복사/붙여넣기만으로 최대 4인 풀메시 직결
- **3070 8GB VRAM 친화적**: Electron·웹뷰 없이 단일 D3D11 Zero-Copy(WGC + Media Foundation HW H.264) 파이프라인
- **게임 소리만 깔끔하게 전달**: Windows WASAPI Process Loopback으로 선택한 게임 프로세스 오디오만 캡처 (디스코드 음성 에코 방지)
- **보더리스 토널 다크 UI**: 순수 블랙 캔버스 + 무테두리 8px 라운드 타일 + 호버 HUD + 슬림 하단 독

## 빠른 사용법

1. GitHub Actions(`Build Windows Release`) 아티팩트에서 `HangGangView.exe` 다운로드 (설치 불필요)
2. 실행 후 닉네임 입력 → 방장은 **방 만들기**, 팀원은 **초대 코드 붙여넣기 → 입장**
3. 하단 독에서 공유할 게임 창 선택 후 **`F9`** (또는 **공유 시작**)
4. 팀원 화면 클릭 시 단독 확대, 다시 클릭하거나 `Esc`로 분할 복귀
5. 창을 최소화하면 수신 디코딩이 자동으로 일시정지되어 게임 중 리소스 사용이 최소화됩니다.

## 빌드 (Windows)

```powershell
cargo test -p hanggang-core
cargo build --release -p hanggang-app
```

빌드 산출물: `target\release\HangGangView.exe`
