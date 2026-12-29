# ASB — High-Performance Web App Runtime Browser

**ASB**는 일반 웹서핑(탭·확장·동기화·절전)을 위한 브라우저가 아니라, **무거운 웹 기반 프로그램(RisuAI/RisuBard, Twine/HTML5 웹게임, 로컬 웹앱 등)을 고사양 게임처럼 하드웨어 리미트를 풀어 실행**하는 Windows용 경량 고성능 웹 런타임 브라우저입니다.

---

## 주요 특징

* **OS 게임 모드 스케줄링 & EcoQoS 자동 해제 (`asb-core`)**
  * 호스트 및 WebView2 자식 렌더러·GPU 프로세스 트리 전체에 `HIGH_PRIORITY_CLASS`, 1ms 고해상도 타이머, **Windows 11 효율성 모드(EcoQoS) 강제 해제** 적용
* **하드웨어 가속 리미트 해제 (`asb`)**
  * 외장 고성능 GPU 강제(`--force-high-performance-gpu`), ANGLE D3D11 + GPU/OOP 래스터화 + WebGPU + 6GB GPU 타일 예산 + 8개 병렬 래스터 스레드 + 16GB V8 힙·128MB Nursery + 4GB 디스크 캐시
  * 백그라운드/창 가림 타이머 스로틀링, 확장프로그램, 동기화 오버헤드 제거
* **인프로세스 Rust 멀티GB RAM 가속 서버 & 무제한 Virtual Blob 엔진 (`asb-server`)**
  * **Chromium 500MB Blob 한도 돌파 (`AsbBigBlob` + Rust 8GB Virtual Blob Store)**: 250MB~수 GB짜리 단일 HTML 게임·대용량 ZIP/에셋 팩이 Chrome/Edge에서 `net::ERR_BLOB_OUT_OF_MEMORY`로 깨지는 현상을 브라우저 레벨에서 투명하게 해결 — 대용량 `Blob`과 `.slice()`를 Chromium 500MB `BlobMemoryController` 대신 Rust 청크 RAM 저장소(최대 8GB, O(1) 제로카피 슬라이싱, `<video>`용 HTTP Range 206 스트리밍 지원)로 자동 오프로드
  * **로컬 Twine / HTML5 게임 자동 서버**: `.html` 파일을 열거나 창에 드래그앤드롭하면 디렉터리별 **고정 로컬 포트(`18000~27999`) + 4GB RAM 캐시**로 서빙해 `file://` 제약을 없애고 **`localStorage`/`IndexedDB` 세이브를 영구 유지**
  * **로컬 웹앱(RisuBard `localhost:7777` 등) 가속 프록시**: 불변 에셋(`/api/asset/*`, `/assets/*`, `/lua/*`)과 무거운 목록/채팅 조회를 Rust RAM 캐시로 가속하고, 쓰기/삭제 시 안전 무효화 (WebSocket/SSE 제로 버퍼링 직통)
* **3중 영구 저장 금고 (Permanent Storage Vault)**
  * **포터블 저장소 (`ASB.exe` 옆 `data\Profile`)**: RisuAI(`risuai.net`), Twine 등의 IndexedDB·LocalStorage·OPFS 데이터를 OS 임시 폴더가 아닌 실행 파일 옆 고정 폴더에 저장해 폴더 통째로 백업·이동 가능 (`--data-dir`로 변경 가능)
  * **자동 삭제 방지 (Persistent Storage)**: `--unlimited-storage` + 페이지 로드 시 `navigator.storage.persist()` 자동 승격으로 디스크 여유 부족 시 브라우저가 임의로 저장소를 비우는 현상(LRU Eviction) 방지
  * **NTFS 하드링크 5세대 자동 스냅샷 (`data\snapshots\`)**: 종료 시마다(또는 `F1` HUD의 `Snapshot` 버튼으로 수동) IndexedDB·LocalStorage를 추가 디스크 용량을 거의 쓰지 않는 NTFS 하드링크로 1초 이내 백업. DB가 꼬여도 `ASB.exe --restore-latest`로 직전 정상 상태로 즉시 복구
* **다운로드 관리**
  * 웹앱에서 내보낸 백업/봇/세이브 파일은 기본적으로 Windows 기본 **`다운로드` 폴더(`%USERPROFILE%\Downloads`)**에 저장되며, 동일 파일명 자동 번호 부여 및 화면 우측 하단 알림 토스트 표시 (`--download-dir`로 변경 가능)
* **Windows 한글/CJK IME 안정화 (`asb`)**
  * WebView2 아웃오브프로세스 TSF 브릿지에서 흔히 발생하는 **한글 조합창 좌상단 `(0,0)` 이탈 및 1글자 지연 입력 버그**를 해결하기 위해 기본 인라인 IMM32 모드(`--disable-features=...,TSFImeSupport`, 필요 시 `--tsf-ime`로 복원 가능) 적용
  * `WM_SETFOCUS` 동기 이중 `MoveFocus` 제거 + 지연 포커스 동기화, `WM_SIZE`/`WM_EXITSIZEMOVE` 시 `NotifyParentWindowPositionChanged()` 동기화, 호스트 창 `WM_IME_STARTCOMPOSITION` 가드 및 JS `isComposing` 가드 적용
* **몰입형 풀스크린 UI**
  * 콘솔창 없는 순수 Windows GUI 실행 파일 (`ASB.exe`)
  * 기본 다크 미니멀 배경화면 홈 (`ASB.exe` 옆에 `wallpaper.png`/`jpg`/`webp`를 두면 커스텀 배경화면 적용)
  * **주소창 기본 접힘**, **HUD 기본 OFF** — 웹앱/게임 화면을 100% 가리지 않음

---

## 단축키 & 사용법

| 단축키 / 동작 | 기능 |
| :--- | :--- |
| **`Ctrl+L`** / **`Alt+D`** / **`F6`** / **화면 최상단 마우스 오버** | 접이식 주소창 열기/닫기 |
| **주소창 `파일` 버튼** 또는 **`.html` 파일 드래그앤드롭** | Twine / 로컬 HTML5 웹게임 즉시 실행 |
| **`F11`** / **`Alt+Enter`** / **주소창 `⛶` 버튼** | 보더리스 전체화면 전환 (웹앱/게임의 HTML5 전체화면 API도 자동 연동) |
| **`F1`** | 실시간 성능 HUD 토글 (FPS, 1% Low, DOM/IMG, V8 Heap, RAM 캐시, EcoQoS) |
| **`F2`** | 실시간 로그 콘솔 토글 (`asb.log` 파일에도 자동 기록) |
| **`F12`** | Chromium DevTools 열기 |

### 커맨드라인 옵션 (선택)

```powershell
# 기본 실행 (ASB 홈 화면)
.\ASB.exe
.\ASB.exe --fullscreen        # 보더리스 전체화면으로 바로 시작

# 로컬 Twine / HTML5 게임 바로 열기
.\ASB.exe "E:\Games\MyTwineGame\index.html"

# 임의의 URL 또는 로컬 서버 바로 열기
.\ASB.exe "http://localhost:7777"
.\ASB.exe "https://example.com"

# 메모리/GPU/디버거 튜닝 옵션
.\ASB.exe --ram-mb 8192 --vram-mb 6144 --raster-threads 12 --v8-heap-mb 16384
.\ASB.exe --debug-port 9222   # 필요 시 로컬 CDP 원격 디버깅 활성화
.\ASB.exe --tsf-ime           # (선택) 기본 IMM32 대신 Windows TSF IME 강제 사용

# 영구 저장 금고(Vault) & 다운로드 폴더 옵션
.\ASB.exe --restore-latest                   # 직전 정상 스냅샷으로 IndexedDB/LocalStorage 즉시 복구
.\ASB.exe --data-dir "D:\ASB_Vault"          # 프로필·스냅샷 저장 경로 변경
.\ASB.exe --download-dir "D:\Downloads"      # 다운로드 저장 경로 변경
```

> **참고 (Windows SmartScreen):** 코드 서명 인증서가 없는 오픈소스 빌드이므로 최초 실행 시 Windows Defender SmartScreen 경고가 표시될 수 있습니다. **`추가 정보` → `실행`**을 클릭하면 정상 실행됩니다.

---

## 프로젝트 구조

```text
ASB/
├── crates/
│   ├── asb-core/      # Windows OS 고우선순위, 1ms 타이머, 자식 프로세스 EcoQoS 해제
│   ├── asb-server/    # 4GB RAM LRU 캐시 프록시, 로컬 Twine 고정포트 정적 서버, 실시간 로그 버퍼
│   └── asb/           # ASB.exe GUI 바이너리, 배경화면 홈, 접이식 주소창, 파일 다이얼로그, HUD/로그
└── .github/workflows/ # GitHub Actions CI & Windows 릴리즈 자동 패키징
```

---

## 직접 빌드 (Windows)

### 요구 사항
* Windows 10 / 11 (Microsoft Edge WebView2 Runtime — Windows 11 기본 내장)
* Rust (`rustup`)

```powershell
cargo build --release -p asb
```

빌드된 `target\release\ASB.exe`를 실행합니다. (`x86_64-pc-windows-gnu`로 빌드한 경우 `WebView2Loader.dll`을 `ASB.exe`와 같은 폴더에 함께 둡니다. `x86_64-pc-windows-msvc` 빌드 시 단일 exe로 정적 링크됩니다.)

---

## 보안 주의사항 (Security Notice)

ASB는 Chromium 프로세스 샌드박스·Site Isolation·HTTPS 검증을 유지하며, 내부 IPC는 세션별 128-bit 비밀 토큰으로 보호되고 내부 API(`/__asb/*`)는 루프백 동일 출처로만 제한됩니다.

다만 **신뢰할 수 있는 로컬 웹앱·웹게임의 최대 성능**에 초점을 맞추었기 때문에 일반 온라인 웹서핑에는 적합하지 않습니다:
* 피싱·악성 URL 차단(Safe Browsing) 및 광고/추적 차단 확장 기능이 없습니다.
* 프로세스 고우선순위(`HIGH_PRIORITY_CLASS`, EcoQoS 해제)와 대용량 메모리 한도가 적용되어 있어, 악성 외부 스크립트가 PC 자원을 일반 브라우저보다 강하게 점유할 수 있습니다.
* 외부 온라인 웹사이트로 이동할 때는 최초 1회 경고 화면이 표시되며, 주소창에 `⚠ 외부 웹` 배지가 유지됩니다. 금융·계정 로그인 등 일반 웹서핑은 Chrome/Firefox/Edge 사용을 권장합니다.

---

## License

[MIT](LICENSE)
