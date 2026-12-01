# open_mess - status konta ustawiany przez agenta

Data: 2026-11-27
Status: przyjęty (po R10, GLM pominięty decyzją właściciela); krok 0 wykonany
Powiązane: `.specs/2026-10-26-open-mess-design.md` (8.4-8.6 - narzędzia, akcje oczekujące, uprawnienia; 9.2 - współistnienie z oficjalnym klientem), `docs/protocols/teams.md` (sekcja 12 i "Needs live capture" 20-23).

## 1. Cel

Agent może odczytać i ustawić status konta: dostępność (dostępny, zajęty, nie przeszkadzać, zaraz wracam, z dala, niewidoczny, albo powrót do automatycznego), czas jej wygaśnięcia i opis statusu. Dwa nowe wspólne narzędzia rdzenia, `get_status` i `set_status`, pierwsza implementacja w module Teams.

Decyzje właściciela z 2026-11-27 (pytane przed specem):

- O1. Zapis idzie według uprawnienia **konta**: `never` - odmowa, `confirm` - czeka na zatwierdzenie, `autonomous` - agent ustawia od razu. Status nie należy do żadnej rozmowy, więc nadpisania per rozmowa go nie dotyczą.
- O2. Zakres: dostępność z wygaśnięciem i resetem, opis statusu (ustaw i wyczyść), odczyt bieżącego statusu.
- O3. Wspólne narzędzia `set_status` i `get_status` z wartościami neutralnymi dla platform, nie `teams_set_status`.
- O4. To świadome odstępstwo od "open_mess niczego nie zmienia w oficjalnym kliencie": status ustawiony przez open_mess jest statusem użytkownika, więc oficjalny klient i współpracownicy go widzą. Poza O5 open_mess nadal nie publikuje własnej obecności ani aktywności.
- O5 (właściciel, 2026-11-27, po szkicu): ma się dać ustawić status "aktywny", który nie przechodzi w "z dala od komputera". Wymuszona dostępność tego nie daje (docs 12.3), więc na czas trybu `keep_active` open_mess publikuje własny endpoint obecności i zgłasza aktywność, jak aktywne urządzenie. To drugie odstępstwo, większe niż O4: inni widzą użytkownika jako dostępnego, gdy nie ma go przy komputerze. Działa tylko, gdy użytkownik albo agent to włączy, i tylko do wyłączenia albo `until`.

## 2. Kontekst w kodzie (sprawdzony)

- `crates/open-mess/src/tools/shared.rs`: lista wspólnych narzędzi (`tools()`), walidacja argumentów typami ze `deny_unknown_fields` (`validate`, `strict`), typy wyników modułu z odrzucaniem nieznanych pól. `account` jest zdejmowany z argumentów, moduł dostaje resztę.
- `crates/open-mess/src/tools/mod.rs`, `Registry::run`: narzędzie z `Kind::for_tool(name)` idzie do `Pending::create`; reszta przez `readable(...)` i `call_account` (wywołanie `handle.call(konto, narzędzie, args)` i `finish`). `Registry::call` liczy zapis (`writes`) po `Kind::for_tool`.
- `crates/open-mess/src/pending.rs`: `Kind { Send, Edit, React, ModuleTool }`; `create` bierze `permissions::effective(store, konto, Some(rozmowa))`; przy `Confirm` woła `describe_target` modułu, liczy odcisk celu i dodaje `Preview`; `run` przed wykonaniem porównuje odcisk (gdy niepusty), sprawdza ponownie uprawnienie i woła moduł z limitem `CALL_TIMEOUT`. Kolumna `conversation` tabeli `pending` jest tekstem; akcja jest wykonywana narzędziem modułu `kind.tool()`.
- `crates/open-mess/src/permissions.rs`: `effective(store, konto, None)` zwraca wiersz konta (rozmowa `''`) albo `DEFAULT` (`read: true`, `write: Confirm`).
- `crates/open-mess/src/approval.rs`, `Prompt::new`: tytuł i treść powiadomienia per `Kind`; `crates/open-mess/src/ui/commands.rs` (`Waiting`) i `crates/open-mess/ui/app.js` (`kinds()`, karta akcji) pokazują to samo w oknie.
- `modules/teams/src/tools.rs`, `call`: tabela nazw narzędzi; nieznane narzędzie to `ModuleError::NotSupported`. `api::read` / `api::write` wykonują żądanie z tokenem usługi (`Service`, `api.rs:87`) i obsługą 401/429.
- `modules/teams/src/manifest.rs`: `HOSTS` i `SCOPES`. Zmiana manifestu oznacza ponowne zatwierdzenie modułu przez użytkownika (`modules.rs`, `ApprovalReason::ManifestChanged`).
- `modules/teams/src/authsvc.rs`: `ServiceDirectory` z `regionGtms`; fixture `tests/fixtures/authsvc_ok.json` ma `unifiedPresence`.
- `modules/test-echo/src/lib.rs`: moduł testowy kontraktu; obsługuje `send`, `edit_message`, `react`.
- Protokół: `docs/protocols/teams.md` 12 (analiza statyczna pakietu 26304): `PUT v1/me/forceavailability/`, `PUT v1/me/publishnote`, `POST v1/presence/getpresence/`.

## 3. Decyzje

### 3.1 Narzędzia

`get_status` (odczyt):

- Argumenty: `account` (wymagany).
- Uprawnienie: `effective(konto, None).read`, sprawdzane własnym krokiem w `Registry::run`, nie przez `readable()` (ta dla narzędzia bez rozmowy używa `readable_anywhere`, które przepuszcza konto z odczytem tylko w jednej rozmowie). Status jest daną konta, więc nadpisania rozmów nie mają znaczenia w żadną stronę.
- Wynik: `{"availability": <wartość>, "activity": <tekst, opcjonalnie>, "message": <tekst, opcjonalnie>, "message_until": <RFC 3339, opcjonalnie>, "forced": <bool>, "until": <RFC 3339, opcjonalnie>, "keep_active": <bool>, "keep_active_until": <RFC 3339, opcjonalnie>}`. `forced` i `until` pochodzą z `forcedAvailability` odpowiedzi (docs 12.3); `keep_active` i `keep_active_until` dopisuje rdzeń ze swojej tabeli (3.4), nie moduł ani usługa. `availability` to jedna z wartości `set_status` (bez `auto`) albo `unknown`. `activity` to surowa nazwa aktywności platformy (np. `InACall`), obcięta do 64 znaków i ograniczona do `[A-Za-z0-9_]`. Opis statusu jest tekstem użytkownika, nie cudzym, więc nie trafia pod `untrusted`; rdzeń obcina go do 280 znaków.

`set_status` (zapis):

- Argumenty: `account` (wymagany), `availability` (enum `available`, `busy`, `do_not_disturb`, `be_right_back`, `away`, `offline`, `auto`), `message` (0-280 znaków, jedna linia: bez nowej linii, bez separatorów linii U+2028 i U+2029 i bez żadnego znaku, który `approval::clean` usuwa z podglądu (znaki sterujące i znaki kierunku tekstu), czyli walidacja wymaga `clean(message) == message`, żeby zatwierdzany podgląd był dokładnie tym, co wyjdzie; pusty czyści opis), `until` (RFC 3339, w przyszłości, najwyżej 31 dni naprzód). Wymagany jest co najmniej jeden z `availability`, `message`, `keep_active`. Samo `availability: auto` jest poprawne: resetuje dostępność i nie rusza opisu. `until` dotyczy tego, co wywołanie ustawia (dostępności innej niż `auto`, opisu, trybu `keep_active`); wywołanie, w którym `until` nie ma czego dotyczyć, to błąd argumentów: `until` wymaga dostępności innej niż `auto`, niepustego `message` albo `keep_active: true` (np. `{availability: auto, message: "", until}` jest błędem).
- `auto` wraca do statusu wyliczanego przez platformę. `offline` to "niewidoczny".
- `keep_active` (bool, opcjonalny): `true` włącza utrzymywanie statusu aktywnego (3.4), `false` je wyłącza. To osobna operacja: w jednym wywołaniu z `keep_active` nie wolno podać `availability` ani `message` (błąd argumentów), tylko `until` przy `true` (koniec trybu; bez `until` tryb trwa do wyłączenia). Jedno wywołanie to wtedy jedno żądanie do platformy i jedna rzecz do zatwierdzenia. Tryb nie zmienia wymuszonej dostępności: przy wymuszonym `busy` czy `away` inni dalej widzą tamten status, a opis narzędzia mówi, żeby najpierw ustawić `availability: auto` albo `available`. Ustawienie później innej dostępności trybu nie wyłącza; wyłącza go tylko `keep_active: false`, `until`, usunięcie konta i odebranie zapisu.
- Wynik jak inne zapisy: `{"action", "state", "detail"}`; akcja jest widoczna w `pending` z rodzajem `set_status` i pustą rozmową.
- Walidację robi rdzeń (typ w `shared.rs`), zanim powstanie akcja; moduł sprawdza to samo jeszcze raz, bo jego argumenty przychodzą z bazy. Akcja zatwierdzona po czasie z własnego `until` (krótkie `until`, późne zatwierdzenie) nie jest wykonywana: rdzeń sprawdza `until` przed wywołaniem modułu i kończy ją jako `voided` z tekstem "the time in until has passed; nothing was changed".

### 3.2 Akcja i uprawnienia

- Nowy `Kind::Status` (kolumna `kind`: `set_status`, narzędzie modułu `set_status`), rozmowa `''`.
- `Pending::create` dla `Kind::Status` bierze `effective(konto, None)`. `Never`: `NotAllowed("changing this account's status is not allowed")`. `Autonomous`: akcja `Approved` i wykonanie od razu. `Confirm`: akcja `Waiting` (limit `MAX_WAITING` jak dotąd), bez `describe_target` (nie ma rozmowy ani celu).
- Odcisk akcji `Waiting`: stała `status`. `run` dla `Kind::Status` nie woła `describe_target` i nie porównuje odcisku: zatwierdzenie pokazuje dokładne argumenty, a nic poza nimi nie decyduje o skutku. Ponowne sprawdzenie uprawnienia przed wykonaniem zostaje, na poziomie konta: `Never` unieważnia akcję z tekstem "changing this account's status is not allowed any more; nothing was changed" (dzisiejszy tekst mówi o rozmowie).
- `Preview` akcji: `conversation_title` pusty, `participants` puste, `text` to opis zmiany złożony przez rdzeń z argumentów, po jednej linii na argument: `availability: busy`, `until: 2026-11-27T15:00:00Z`, `message: ...` (albo `message: (cleared)`). `message` nie może zawierać nowej linii (3.1), więc nie podrobi drugiej linii podglądu; linia `message` jest zawsze ostatnia.
- Powiadomienie (`approval.rs`): tytuł "open_mess: zatwierdź zmianę statusu" / "open_mess: approve status change"; treść to linie z `text`; wiersz rozmowy pokazuje samo konto; bez listy uczestników i bez zdania o rozmowie.
- Okno: `kinds()` dostaje `set_status` ("Zmiana statusu" / "Status change"); karta pokazuje konto i blok "Nowy status" z `text`, bez wiersza rozmowy i uczestników.
- Wynik wykonania: sukces modułu to `Done`. Limit czasu albo awaria modułu to `Uncertain` jak dotąd, ale z tekstem "it may have reached the platform - check with get_status before trying again" (dziś tekst mówi o rozmowie). `Pending::recover` (akcje, które biegły, gdy demon się zatrzymał) nie zna rodzaju akcji w swoim zapytaniu, więc jego stały tekst zmienia się na "check the conversation or the status before trying again". `PUT` statusu jest idempotentny, więc ponowienie po `uncertain` jest bezpieczne; agent decyduje sam.
- `Registry::call` liczy `set_status` jako zapis (bramka aktualizacji) przez `Kind::for_tool`.
- Opis narzędzia `pending` wymienia `set_status` obok `send, edit, react`.

### 3.3 Moduł Teams

- Nowy plik `modules/teams/src/presence.rs`: budowa trzech żądań i dekoder odpowiedzi `getpresence`, bez sieci (jak `chat.rs`).
- Mapowanie: `available` - `Available`, `busy` - `Busy`, `do_not_disturb` - `DoNotDisturb`, `be_right_back` - `BeRightBack`, `away` - `Away`, `offline` - `{"availability":"Offline","activity":"OffWork"}`, `auto` - `PUT` bez treści. `until` idzie jako `desiredExpirationTime` (dostępność) i `expiry` (opis), w UTC z milisekundami, jak `toISOString()`.
- Odczyt: `AvailableIdle` - `available`, `BusyIdle` - `busy`, `PresenceUnknown` i każda nieznana wartość - `unknown`.
- Opis statusu wychodzi z wyeskejpowanym HTML (`text::escape_html`): krok 0 pokazał, że usługa usuwa znaczniki z nadesłanego tekstu i zapisuje `&` jako `&amp;`, więc bez eskejpowania `<b>` zniknęłoby z opisu. Przy odczycie tekst przechodzi przez `html_to_markdown`. Wyczyszczony opis usługa zwraca jako obiekt z pustym `message`: to brak opisu. Opis, którego `expiry` minęło, też jest pomijany, jak w oficjalnym kliencie (docs 12.3). Bez wzmianek i bez `<pinnednote>`.
- Kolejność w `set_status` z obiema częściami: najpierw dostępność, potem opis. Błąd pierwszego żądania kończy wywołanie błędem bez drugiego; błąd drugiego po udanym pierwszym to `ModuleError::Uncertain` z tekstem, że dostępność się zmieniła, a opis nie.
- Nagłówki: `Content-Type: application/json`, `x-ms-client-user-agent: Teams-V2-Desktop`, `x-ms-correlation-id: <uuid v4>`. Bez `x-ms-endpoint-id` (open_mess nie ma endpointu obecności) i bez `x-ms-client-caller`.
- Baza URL: `regionGtms.unifiedPresence` (krok 0: `https://presence.teams.microsoft.com`); nowe pole katalogu usług. Host spoza wzorców manifestu blokuje polityka sieci hosta (`Platform`, "request blocked", jak dla innych usług); moduł sam manifestu nie sprawdza. Przekierowania: dokładnie jak usługa czatu (`BehaviorOverride: redirectAs404` i `regional()` w `api.rs`: 404 z `Location` tylko w obrębie tego samego hosta); przekierowanie na inny host to błąd. W kroku 0 usługa nie przekierowała żadnego żądania.
- Token: `Service::Presence` z zasobem obecności, nowy zakres `https://presence.teams.microsoft.com/.default` w `SCOPES` (krok 0: Windows wydaje go po cichu, `scp` `PresenceRW`; usługa przyjmuje też token warstwy pośredniej, ale oficjalny klient wysyła token obecności i open_mess robi to samo). Odmowa tokenu obecności (konto bez WAM, którego odświeżenie dla nowego zakresu kończy się `consent_required` albo `interaction_required`; docs "Needs live capture" 25) nie może zepsuć konta: dla `Service::Presence` moduł zwraca wtedy `ModuleError::Platform("status is not available for this account")` i nie zgłasza hostowi `AuthRequired`; tak samo, gdy usługa obecności odpowiada 401 także na nowy token (druga odmowa w `api::send`): każde `AuthRequired` z żądania obecności zamienia się w `Platform`, zanim dojdzie do `with_session` (`host::session`), bo sesja czatu działa dalej. Konto zostaje `online`, a narzędzia statusu po prostu zwracają błąd. Prawdziwą utratę sesji wykryje jak dotąd pierwsze żądanie do usługi czatu.
- Manifest: hosty `presence.teams.microsoft.com` i `*.presence.teams.microsoft.com`. Zmiana manifestu wymaga ponownego zatwierdzenia modułu przez użytkownika po aktualizacji; to oczekiwane i trafia do opisu wydania.
- Tylko HTTP 200 jest sukcesem (dla `PUT v1/me/endpoints/` także 201); odpowiedź na zapis ma puste ciało (krok 0). Wszystkie żądania obecności są idempotentne (`PUT` ustawia stan, `POST getpresence` czyta, `POST reportmyactivity` i `DELETE` można powtórzyć), więc nowa funkcja `api::idempotent` ponawia 429 i 5xx przez `retry::decide` jak odczyty (`api::send(.., false)`), a nie jak zapis wiadomości (`api.rs:535`), który przy 5xx zwraca `Uncertain` bez ponowienia. Różni się od ścieżki odczytu jednym: gdy żądanie zapisu (`PUT`, `DELETE`) wyszło, a odpowiedź nie przyszła (błąd transportu, limit czasu), wynik to `ModuleError::Uncertain`, nie `Platform`, bo status mógł się zmienić; dla `getpresence` zostaje `Platform`. Żadnych własnych pętli ponowień.
- Moduł nie loguje wartości statusu ani opisu, tylko kod odpowiedzi i stałe teksty.

### 3.4 Utrzymywanie statusu aktywnego (`keep_active`)

Zasada: tryb jest włączony wtedy i tylko wtedy, gdy rdzeń ma jego wiersz. **Rdzeń** trzyma wiersz i zegar; **moduł** nie ma zegara ani stanu trybu i wysyła bicie serca tylko wtedy, gdy rdzeń go o to poprosi. Nie ma więc nic do wznawiania po restarcie, logowaniu czy wymianie modułu i nic do wyłączania w module, gdy wiersz znika: bez wiersza po prostu nikt nie woła.

Moduł Teams, narzędzie `set_status`:

- `{"keep_active": true}` to jedno "uderzenie" (usługa odpowiada 201 na `PUT` i 200 na `POST`, puste ciała; krok 0): jeśli ta instancja nie opublikowała jeszcze endpointu konta, `PUT v1/me/endpoints/` z `{"id": <id>, "availability": "Available", "activity": "Available", "activityReporting": "Direct", "deviceType": "Desktop"}` i nagłówkiem `x-ms-endpoint-id`; potem `POST v1/me/reportmyactivity/` z `{"endpointId": <id>, "isActive": true}` (docs 12.3). `Direct`, bo open_mess nie zgłasza aktywności przez Trouter. 404 na `POST`: jedno ponowne `PUT` i jedno `POST`. Wywołanie jest idempotentne. `until` moduł ignoruje (pilnuje go rdzeń).
- `{"keep_active": false}`: `DELETE v1/me/endpoints/<id>`, gdy id jest w magazynie; błąd `DELETE` nie jest błędem wywołania, bo endpoint bez bicia serca wygasa sam.
- Id endpointu: własny UUID v4 konta, losowany przy pierwszym uderzeniu i trzymany w magazynie modułu (`presence-endpoint:<konto>`); nigdy id oficjalnego klienta ani id endpointu czatu. "Opublikowano w tej instancji" to flaga w pamięci.
- `sign-out` (usunięcie konta) wysyła `DELETE`, gdy id jest w magazynie, i kasuje id. `end-sessions`, `restore` i `sign-in` nie robią w tej sprawie nic.

Rdzeń:

- Nowa tabela `keep_active (account TEXT PRIMARY KEY, until_ms INTEGER)` w `store.rs`.
- Wszystkie operacje trybu jednego demona idą pod jednym asynchronicznym zamkiem (`keep_active` w `Pending`), w całości: zmiana wiersza i wywołanie modułu. Dwie równoległe akcje wykonują się więc jedna po drugiej i wiersz odpowiada tej, która wykonała się ostatnia.
- Przy `confirm` akcja `set_status` powstaje tylko, gdy moduł konta działa (jak `send`, przez `module()`), inaczej błąd od razu.
- Akcja `keep_active: true` (po zatwierdzeniu albo autonomiczna): pod zamkiem najpierw wstawia albo aktualizuje wiersz jednym zapytaniem, które w tej samej transakcji sprawdza, że konto istnieje w tabeli kont i nie jest `removing` oraz że jego zapis nie jest `never` (`INSERT ... WHERE EXISTS ... AND ... ON CONFLICT DO UPDATE`); gdy wiersz nie powstał, akcja kończy jako `voided` bez wołania modułu. Potem woła moduł (pierwsze uderzenie). Usunięcie konta, dodanie go od nowa albo odebranie zapisu w trakcie kasuje wiersz (punkty niżej), więc po odpowiedzi modułu akcja sprawdza, czy wiersz nadal jest. Sukces i wiersz jest: tryb działa. Sukces, ale wiersza już nie ma (także gdy zapis odebrano i zaraz przywrócono, bo przywrócenie wiersza nie tworzy): best-effort `keep_active: false` do modułu (dla usuniętego konta `sign-out` już wysłał `DELETE`) i akcja `voided`. Błąd albo `uncertain` modułu: wiersz jest kasowany (także wiersz z wcześniejszego włączenia), best-effort `keep_active: false`, akcja kończy z wynikiem modułu; kolejnych uderzeń nie będzie.
- Akcja `keep_active: false`: pod zamkiem najpierw kasuje wiersz, potem woła moduł (`DELETE`, best effort). Tryb jest wyłączony od skasowania wiersza, także gdy moduł nie odpowiada, konto nie ma sesji albo akcja kończy jako `failed`.
- Zegar: zadanie w tle demona co 2 minuty (stała; test podaje krótszą) bierze wiersze i dla każdego, pod zamkiem: wiersz z `until_ms` w przeszłości kasuje i woła moduł z `keep_active: false` (best effort); wiersz konta z zapisem `never` i wiersz bez konta w tabeli kont kasuje (nie powinny istnieć, patrz niżej; to druga linia obrony); dla pozostałych kont w stanie `online` woła moduł z `keep_active: true`. Konta `offline`, `auth-required` i `removing` oraz konta bez działającego modułu pomija, zostawiając wiersz: tryb wraca sam przy pierwszym tyknięciu po powrocie konta. Uderzenie rejestruje się jak zapis (`module_writes().start()`), więc w trakcie aktualizacji albo skanu modułów jest pomijane do następnego tyknięcia. Błąd uderzenia trafia do logu jako rodzaj błędu i nie zmienia wiersza. Zamek jest brany osobno na każde konto, nie na całe tyknięcie, a następne tyknięcie liczy się od końca poprzedniego przebiegu, więc wolny moduł opóźnia uderzenia, ale ich nie nakłada.
- `permissions::set` z `write: never` dla wiersza konta kasuje wiersz trybu w tej samej transakcji. Od tej chwili zegar nie woła modułu, niezależnie od tego, czy moduł działa, jest wymieniany czy zablokowany; endpoint wygasa po stronie usługi. Okno woła dodatkowo `keep_active: false` (best effort), żeby status wrócił od razu.
- `Accounts::remove` kasuje wiersz razem z kontem, w tej samej transakcji co wiersz konta; dodanie konta (`add`), które tworzy nowy wiersz konta, kasuje ewentualny wiersz trybu o tym id, więc konto dodane ponownie nigdy nie dziedziczy trybu; ponowne zalogowanie istniejącego konta (`add` aktualizujące wiersz konta, `renew`) trybu nie rusza.
- `get_status` dopisuje `keep_active` i `keep_active_until` z wiersza do wyniku modułu; moduł tych pól nie zwraca (wynik modułu z nimi jest odrzucany jak każde nieznane pole). Gdy moduł nie odpowiada (konto `auth-required`, `offline`), `get_status` kończy się błędem jak każdy odczyt; stan trybu jest wtedy widoczny w narzędziu `accounts`, które przy każdym koncie z wierszem pokazuje `keep_active: true` i `keep_active_until` (z tabeli, bez modułu). `accounts` dopisuje te dwa pola tylko kontom, którym wolno czytać (`effective(konto, None).read`), tak jak `get_status`; konto z `read: false` pokazuje się w `accounts` bez nich.

Pozostałe:

- Zatwierdzenie pokazuje linię `keep_active: on until <czas>`, `keep_active: on until turned off` albo `keep_active: off`, a przy włączaniu zdanie, że inni będą widzieć konto jako dostępne także pod nieobecność użytkownika. Niczego poza tą linią akcja nie zmienia.
- Zamknięcie demona nie wysyła `DELETE` (start może nastąpić za chwilę); endpoint bez bicia serca wygasa po stronie usługi po około 6 minutach (krok 0), a po starcie zegar bije dalej. Opis narzędzia mówi, że po wyłączeniu demona albo utracie sieci status wraca do automatycznego w ciągu kilku minut.
- Opisy narzędzi mówią, że `keep_active` oznacza włączony tryb, a nie skutek: skutek widać w `availability`.
- Tryb nie rusza opisu statusu ani statusu w trakcie rozmowy: usługa sama łączy endpointy (rozmowa w oficjalnym kliencie dalej daje `InACall`).
- Krok 0 ("Live results" 24) potwierdził ten mechanizm: endpoint z uderzeniami co 2 minuty trzyma `Available` na bezczynnym komputerze, a samo wymuszone `Available` nie przykrywa `Away`, więc trybu nie da się zastąpić zwykłym ustawieniem statusu.

### 3.5 Moduł testowy

`modules/test-echo`: `set_status` zapisuje argumenty pod kluczem `status` w swoim magazynie i zwraca `{}`; narzędzie testowe `status_args` zwraca je bez zmian (do sprawdzenia, co moduł dostał). `get_status` buduje poprawny wynik odczytu: `availability` z zapisanych (`auto` i brak dają `unknown`), `message` gdy niepusty, `message_until` i `until` z zapisanego `until`, `forced: true` gdy dostępność zapisano i nie jest `auto`; pól `keep_active` nie zwraca (dopisuje je rdzeń, 3.4); wywołania z `keep_active` liczy w kluczach `beats` (`true`) i `stops` (`false`), które zwraca `status_args`, i nie nadpisują one zapisanego statusu; dla konta `odd` zwraca wynik z nieznanym polem, a dla konta `odd-value` nieznaną dostępność (kryterium 7). Dla `message: "fail"` zwraca `Platform`, dla `message: "hang"` nie wraca (limit czasu), żeby przetestować `failed` i `uncertain`.

### 3.6 Dokumenty

- `AGENTS.md`, "Never disturb the official clients": drugie odstępstwo, z odwołaniem do tego speca (O4, O5): status ustawiony narzędziem `set_status` jest widoczny w oficjalnym kliencie i u innych, a w trybie `keep_active` open_mess publikuje jeden własny endpoint obecności i zgłasza aktywność; poza tym trybem nie publikuje obecności ani aktywności.
- `.specs/2026-10-26-open-mess-design.md` 8.5: dwie pozycje na liście wspólnych narzędzi; 9.2 (zdanie "nie publikuje obecności ani aktywności użytkownika"): dopisane odstępstwa O4 i O5 z odwołaniem do tego speca.
- `docs/protocols/teams.md`: sekcja 12 (już dodana, analiza statyczna) i wyniki kroku 0 w "Live results".

## 4. Kroki

0. **Przechwyt na żywo** (pozycje 20-24 z "Needs live capture"; pozycja 24 wymaga, żeby komputer właściciela był bezczynny kilkanaście minut przy działającym oficjalnym kliencie), z właścicielem przy komputerze i po jego osobnej zgodzie, bo zmienia jego widoczny status na kilka minut: token i host przyjmowane przez `forceavailability` bez `x-ms-endpoint-id`; odpowiedź na ustawienie, wygaśnięcie i reset; `publishnote` (ustaw, wyczyść); `getpresence` dla własnego MRI przed i po. Na końcu reset do stanu sprzed próby. Zapis zredagowany (kody, nazwy kluczy, wartości enumów) w "Live results"; zredagowana odpowiedź `getpresence` jako fixture. Wynik sprzeczny z 3.3 zmienia spec przed kodem. Gdy usługa odrzuca żądania open_mess: stop i pytanie do właściciela.
1. Rdzeń: typy argumentów i wyników w `shared.rs`, `Kind::Status` w `pending.rs` (`create`, `run`, `preview`), powiadomienie w `approval.rs`, okno (`commands.rs`, `app.js`, `i18n`), `get_status` w `Registry::run`.
2. `modules/test-echo`: `set_status` i `get_status`. Testy rdzenia (kryteria 1-7).
3. Moduł Teams: `presence.rs`, `Service::Presence`, katalog usług, manifest, narzędzia w `tools.rs`, uderzenie `keep_active` (id endpointu w magazynie, `sign-out`). Rdzeń: tabela `keep_active`, zamek, zegar w tle demona, kasowanie przy `write: never` i usunięciu konta. Testy (kryteria 8-11, 13-18).
4. Dokumenty z 3.6.
5. Próba na żywo przez demona: `get_status`, `set_status` z zatwierdzeniem, `auto`.

## 5. Dotknięte pliki

- `crates/open-mess/src/tools/shared.rs`, `tools/mod.rs` (także `list_accounts`: pola trybu)
- `crates/open-mess/src/pending.rs`, `approval.rs`
- `crates/open-mess/src/store.rs` (tabela `keep_active`), `accounts.rs` (kasowanie w `remove`), `permissions.rs` (kasowanie przy `write: never`), `daemon.rs` (zadanie zegara)
- `crates/open-mess/src/ui/commands.rs`, `crates/open-mess/ui/app.js` (i tłumaczenia okna)
- `crates/open-mess/tests/write_tools.rs`, `shared_tools.rs`, `pending.rs`, `approval.rs`, `ui.rs`, `ui_en.rs`, `permissions.rs`, `accounts.rs`
- `modules/test-echo/src/lib.rs`
- `modules/teams/src/presence.rs` (nowy), `tools.rs`, `api.rs`, `authsvc.rs`, `manifest.rs`, `session.rs`, `lib.rs`, `component.rs` (`sign-out`)
- `modules/teams/tests/fixtures/presence_*.json` (nowe, zredagowane)
- `crates/open-mess-host/tests/teams/` (fałszywa usługa obecności)
- `AGENTS.md`, `.specs/2026-10-26-open-mess-design.md`, `docs/protocols/teams.md`

## 6. Kryteria akceptacji

1. `set_status` na koncie z `write: never` zwraca `NotAllowed`, nie tworzy akcji i nie woła modułu.
2. Na koncie z `confirm` powstaje akcja `waiting` z rodzajem `set_status`; moduł nie jest wołany do zatwierdzenia; po zatwierdzeniu moduł dostaje dokładnie zwalidowane argumenty i akcja kończy jako `done`; odrzucenie kończy jako `rejected` bez wywołania.
3. Na koncie z `autonomous` moduł jest wołany od razu, wynik ma `state: done`.
4. Nadpisanie `autonomous` na rozmowie przy koncie `confirm` nie pozwala ustawić statusu bez zatwierdzenia; nadpisanie `never` na rozmowie przy koncie `autonomous` go nie blokuje.
5. Uprawnienie konta zmienione na `never`, gdy akcja czeka: zatwierdzenie kończy ją jako `voided`, moduł nie jest wołany. Tak samo akcja z `until`, które minęło przed zatwierdzeniem.
6. Walidacja: brak wszystkich trzech (`availability`, `message`, `keep_active`), nieznana wartość, `until` w przeszłości albo ponad 31 dni naprzód, `message` ponad 280 znaków, z nową linią albo ze znakiem kierunku tekstu (U+202E), `until` z samym `auto`, nieznany parametr - każde to `InvalidArgs` bez akcji. Samo `availability: auto` tworzy akcję, a moduł dostaje `PUT` bez treści i żadnego żądania opisu.
7. `get_status` na koncie bez prawa odczytu zwraca `NotAllowed`, także gdy jedna z jego rozmów ma nadpisanie `read: true`; na koncie z odczytem działa, także gdy rozmowa ma nadpisanie `read: false`; wynik modułu z nieznanym polem albo nieznaną wartością `availability` jest odrzucany; powiadomienie i karta okna dla `set_status` pokazują konto i linie zmiany, bez rozmowy (testy `approval.rs`, `ui.rs`, w obu językach).
8. Teams: każda z siedmiu wartości daje żądanie z 3.3 (metoda, ścieżka, treść, nagłówki; `auto` bez treści; `offline` z `OffWork`), bez `x-ms-endpoint-id`.
9. Teams: opis z `expiry` w przeszłości nie trafia do wyniku `get_status`. `PUT` statusu, na który usługa odpowiada 503, a potem 200, kończy się sukcesem po jednym ponowieniu (nie `Uncertain`); `PUT`, po którym połączenie się zrywa bez odpowiedzi, daje `Uncertain`, a zerwane `getpresence` daje `Platform`; `message` z `<b>` i `&` wychodzi wyeskejpowany; pusty `message` wysyła `{"message":""}`; `until` wychodzi w UTC z milisekundami.
10. Teams: konto, któremu host odmawia tokenu obecności z `interaction required`, dostaje z `get_status` i `set_status` błąd `Platform`, a moduł nie zgłasza `AuthRequired` i kolejne `read_messages` działa (test przez fałszywą usługę). Rdzeń obcina `activity` do 64 znaków `[A-Za-z0-9_]` (inne znaki usuwa) i `message` do 280 znaków. Dekoder `getpresence` na zredagowanej nagranej odpowiedzi daje oczekiwany wynik; odpowiedź z innym MRI, pustą tablicą, statusem innym niż `20000`, za długą albo nie-JSON daje błąd `Platform`, nie panikę; nieznana dostępność daje `unknown`.
11. Teams przez fałszywą usługę (`open-mess-host/tests/teams`): `set_status` z dostępnością i opisem wysyła dwa żądania w kolejności; błąd drugiego daje `Uncertain`; moduł nie wysyła żadnego żądania do `v1/me/endpoints/` ani `reportmyactivity`.
12. `cargo xtask ci` zielone.
13. Teams: pierwsze `keep_active: true` w instancji wysyła `PUT v1/me/endpoints/` z treścią z 3.4 i własnym id, potem `POST reportmyactivity` z `isActive: true`; drugie wysyła samo `POST`; 404 na `POST` daje jedno ponowne `PUT` i jedno `POST`. `PUT` z odpowiedzią 403 kończy wywołanie błędem bez `POST`.
14. Teams: `keep_active: false` i `sign-out` wysyłają `DELETE v1/me/endpoints/<id>` z tym samym id; `end-sessions` i `restore` nie wysyłają nic do `endpoints` ani `reportmyactivity`. Moduł nie ustawia żadnego timera dla trybu: bez wywołania narzędzia nie wychodzi żadne żądanie obecności.
15. Teams: nowa instancja modułu używa tego samego id endpointu co poprzednia (z magazynu) i przy pierwszym uderzeniu publikuje endpoint ponownie.
16. `keep_active` razem z `availability` albo `message` to `InvalidArgs`; `keep_active: true` nie wysyła żadnego żądania do `forceavailability`. Poza wywołaniami `keep_active` moduł nie wysyła żadnego żądania do `v1/me/endpoints/` ani `reportmyactivity` (zastępuje ostatnie zdanie kryterium 11).
17. Rdzeń (moduł testowy liczy uderzenia): po akcji `done` z `keep_active: true` wiersz jest w tabeli, `get_status` i `accounts` pokazują `keep_active: true`, a zegar woła moduł przy każdym tyknięciu; po `keep_active: false` wiersza nie ma i zegar nie woła, także gdy moduł na wyłączenie odpowiedział błędem. Wiersz z `until` w przeszłości znika przy tyknięciu, a moduł dostaje `keep_active: false`. Konto `auth-required` nie dostaje uderzeń, wiersz zostaje, po powrocie do `online` uderzenia wracają bez żadnej akcji. `get_status` na koncie, którego moduł zwraca `AuthRequired`, kończy się błędem, a `accounts` dalej pokazuje tryb; konto z `read: false` nie ma w `accounts` pól trybu.
18. Rdzeń: zapis `write: never` na koncie kasuje wiersz także przy wyłączonym module i przy założonej blokadzie zapisów modułów, a kolejne tyknięcia nie wołają modułu. `write: never` ustawione, gdy akcja włączenia jest w module (moduł testowy czeka na sygnał): po jej powrocie wiersza nie ma i akcja jest `voided`. Włączenie i wyłączenie puszczone równolegle: po obu wiersz odpowiada temu, które moduł wykonał jako drugie. Usunięcie konta kasuje wiersz, a ponownie dodane konto o tym samym id nie ma trybu, także gdy konto usunięto w trakcie akcji włączenia (moduł testowy czeka na sygnał): akcja jest `voided` i wiersz nie powstaje. Przy założonej blokadzie zapisów zegar nie woła modułu i nie zmienia wierszy.

## 7. Threat model

- **Agent** (niezaufany co do intencji): może próbować zmieniać status bez zgody albo zalać użytkownika prośbami. Rdzeń egzekwuje uprawnienie konta, limit `MAX_WAITING` i ponowne sprawdzenie przed wykonaniem. Argumenty są walidowane typami; opis statusu ma 280 znaków, bez HTML (eskejpowany w module), więc agent nie wstawi do statusu wzmianki ani odnośnika jako znacznika.
- **Wstrzyknięcie przez cudze wiadomości**: agent pod wpływem cudzej treści może chcieć wpisać ją do opisu statusu (wyciek do wszystkich, którzy widzą status). Przy `confirm` użytkownik widzi dokładny tekst przed wysłaniem; przy `autonomous` użytkownik świadomie dał kontu zapis bez pytania i to samo ryzyko dotyczy już `send`. Opis narzędzia mówi, że status widzą wszyscy w organizacji.
- **Odpowiedzi usługi obecności** (wrogie): limit rozmiaru ciała jak inne odpowiedzi, dekoder bez indeksowania i bez `unwrap`, nieznane wartości mapowane na `unknown`, teksty obcinane. Opis statusu z odpowiedzi jest tekstem ustawionym na koncie użytkownika (także przez inne jego klienty); rdzeń traktuje go jak dane, nie polecenie, ale nie oznacza `untrusted`, bo nie pochodzi od innych osób.
- **Wynik modułu** (niezaufany): parsowany do typu z `deny_unknown_fields`, `activity` ograniczone do znaków identyfikatora.
- **Logi**: żadnych wartości statusu, opisu, MRI ani adresów ze ścieżką; tylko kody i stałe teksty.
- **Oficjalny klient**: zmienia się tylko to, co użytkownik sam mógłby wybrać w selektorze statusu (O4), a w trybie `keep_active` dochodzi jeden endpoint obecności open_mess z własnym id (O5). Żadnych potwierdzeń odczytu, żadnego `activeendpoint` usługi czatu (ten steruje powiadomieniami na telefon, docs 4).
- **`keep_active` włączony przez agenta pod wpływem cudzej treści**: skutek to fałszywie "dostępny" status do czasu wyłączenia. Przy `confirm` użytkownik zatwierdza włączenie; stan trybu jest widoczny w `get_status`; odebranie zapisu wyłącza tryb nieodwracalnie (wiersz rdzenia znika i zegar przestaje wołać moduł), także gdy moduł akurat nie działa albo jest zablokowany.
- Poza zakresem utwardzania: agent z `autonomous` zmieniający status często. Klient oficjalny dławi powtórzenia; open_mess polega na limitach usługi (429) i nie dodaje własnego licznika.

## 8. Poza zakresem

- Status innych osób (`getpresence` dla cudzych MRI) i subskrypcja zmian obecności.
- Miejsce pracy (`v1/me/workLocation/`), odpowiedzi automatyczne (out of office).
- Wzmianki i "pokaż, gdy ludzie do mnie piszą" w opisie statusu.
- Osobne uprawnienie "status" w oknie: używane jest uprawnienie zapisu konta (O1).
- Reguły wyzwalaczy reagujące na zmianę statusu.

## 9. Rejestr rebutali

(pusty; w R1 wszystkie znaleziska przyjęte)

## Changelog rund

- R0: szkic.
- R0a: O5 - tryb `keep_active` (3.4, kryteria 13-16) po prośbie właściciela; `forced`/`until` w `get_status` z analizy statycznej (docs 12.3).
- R1: fixed - reguła `auto` i `until` doprecyzowana, `message` jednoliniowy (podgląd zatwierdzenia), żądania obecności ścieżką z ponowieniami (Codex); własne sprawdzenie odczytu konta w `get_status`, wynik `get_status` modułu testowego, przekierowania tylko w obrębie hosta, tekst unieważnienia, design 9.2 i `ui_en.rs` (GLM).
- R2: fixed - stan trybu `keep_active` w rdzeniu, moduł nie wznawia sam; usunięcie konta kończy tryb przez `sign-out`, `end-sessions` go nie dotyka (Codex, GLM P1); `write: never` kasuje tryb także przy niedostępnym module (Codex, GLM); wznowienie po ponownym logowaniu (GLM).
- R3: fixed - `keep_active` jako osobna operacja bez `availability` i `message`, bez cichego resetu dostępności (Codex, GLM); wiersz trybu zapisywany ze sprawdzeniem uprawnienia w tej samej transakcji (Codex); stan trybu w `accounts`, `get_status` przy niedostępnym module kończy się błędem (GLM).
- R4: fixed - `message` bez znaków usuwanych z podglądu (Codex); zerwane połączenie przy zapisie statusu daje `uncertain` (Codex, GLM); wynik `get_status` modułu testowego bez pól trybu (Codex, GLM); błąd hosta spoza manifestu i bicie serca per konto (GLM). Wyniki kroku 0 dla statusu i opisu (token, baza, puste ciało, sanityzacja opisu) wpisane w 3.3.
- R5 (GLM APPROVE, Codex REJECT): fixed - zegar bicia serca w rdzeniu zamiast w module: wyłączenie kasuje wiersz przed wywołaniem modułu, `write: never` działa także przy blokadzie zapisów, operacje trybu pod jednym zamkiem (Codex); tekst `recover` i pozycja 25 w "Needs live capture" o tokenie obecności dla kont bez WAM (GLM P3).
- R6 (GLM APPROVE, Codex REJECT): fixed - odmowa tokenu obecności nie przełącza konta w `auth-required`; pola trybu w `accounts` tylko przy prawie odczytu (Codex); liczniki uderzeń w module testowym, pomijanie wygasłego opisu, zamek per konto w zegarze (GLM P3).
- R7 (GLM APPROVE, Codex REJECT): fixed - wiersz trybu powstaje tylko dla istniejącego konta, `add` i zegar kasują osierocone (Codex); akcja zatwierdzona po własnym `until` jest `voided` (GLM P3).
- R7a: krok 0 zakończony ("Live results" 23 i 24): mechanizm z 3.4 potwierdzony, wariant "samo wymuszone `Available`" odpadł; czas wygaśnięcia endpointu (około 6 minut) wpisany.
- R8 (GLM APPROVE, Codex REJECT): fixed - druga odmowa 401 usługi obecności też nie przełącza konta w `auth-required` (Codex); `until` dokładnie, akcja przy `confirm` wymaga działającego modułu, kryterium obcinania wyniku (GLM P3).
- R9 (Codex REJECT, GLM bez werdyktu): fixed - `add` kasuje wiersz trybu tylko przy nowym koncie, nie przy ponownym logowaniu (Codex).
- R10 (Codex REJECT, GLM pominięty decyzją właściciela z 2026-11-27): fixed - wiersz trybu wstawiany przed wywołaniem modułu i sprawdzany po nim, więc odebranie i przywrócenie zapisu w trakcie nie włącza trybu; błąd ponownego włączenia kasuje też wcześniejszy wiersz (Codex). Spec przyjęty przez właściciela po limicie 10 rund.
