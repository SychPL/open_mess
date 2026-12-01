# open_mess - wyzwalacz "zapis rozmowy gotowy"

Data: 2026-11-27
Status: zatwierdzony przez Codex i GLM w rundzie R9 (2026-11-27); szkic zatwierdzony przez właściciela 2026-11-27 ("Zatwierdzam"), dwa rebutale z R5 czekają na jego wgląd (10)
Powiązane: `.specs/2026-10-26-open-mess-design.md` (8.5, 8.6, 8.7, 15), `.specs/2026-11-04-captions-archive.md` (4.4-4.6), `.specs/2026-10-28-local-transcription.md` (4.4-4.6).

## 1. Cel

Właściciel chce "żyjącego mózgu": każda rozmowa ma dostać podsumowanie, a podsumowania mają trafiać w jedno miejsce, które je ze sobą wiąże, wyciąga wnioski i proponuje dalsze kroki. Podsumowuje i wiąże agent (spec archiwum napisów, 1: open_mess niczego nie streszcza i nie pisze do Obsidiana). Agentowi brakuje dziś jednej rzeczy: nikt go nie budzi, gdy rozmowa się skończyła i jej zapis jest gotowy do czytania.

Ten spec dodaje warunek wyzwalacza `recording`: reguła odpala raz dla każdego zapisu rozmowy (napisy albo lokalna transkrypcja dźwięku), gdy zapis jest skończony, i przekazuje agentowi jego identyfikator. Agent czyta zapis przez `get_recording_transcript`, czat rozmowy przez `read_messages` i robi z tym, co właściciel mu kazał.

Najważniejsza własność: **żadna rozmowa nie przepada**, gdy reguła ma program do uruchomienia (kanał do otwartej sesji zostaje tak pewny jak dziś, 2). Dzisiejsze wyzwalacze wiadomości gubią partie (cisza nocna, limit na godzinę, brak sesji, restart demona) i to jest w porządku dla "ktoś do mnie napisał". Dla podsumowań zgubione zdarzenie znaczy spotkanie, którego nie ma w notatkach, czyli dokładnie ten przypadek, od którego zaczęło się archiwum napisów (decyzja z 2026-11-09).

## 2. Cele, nie-cele, anty-cele

Cele:
- reguła `recording` odpala dokładnie raz na zapis, gdy zapis jest gotowy do czytania,
- dostarczenie do programu jest "co najmniej raz": przeszkoda (cisza nocna, limit, zajęty program, zatrzymany demon, trwająca aktualizacja) odkłada dostarczenie, nie kasuje go. Dostarczenie do otwartej sesji (kanał) jest tak pewne jak dziś dla wiadomości i nie bardziej: Claude Code nie potwierdza odbioru powiadomienia, więc open_mess nie ma czego sprawdzić (5.3). Kto chce pewności, daje regule program,
- ładunek wystarcza agentowi, żeby wiedział, co przeczytać, bez zgadywania i bez listowania wszystkich nagrań,
- ta sama droga dla okna i API administracyjnego, te same akcje co dziś (kanał do sesji, uruchomienie programu).

Nie-cele (świadomie poza zakresem):
- wyzwalacz czasowy (codzienna albo tygodniowa synteza): robi to Harmonogram zadań Windows albo harmonogram samego agenta, uruchamiając `claude -p`; open_mess nic tu nie dodaje,
- wyzwalacz "czat ucichł": czaty agent z harmonogramu czyta przez `unread` i `read_messages` z `since`; osobny warunek dopiero, gdy to okaże się za mało,
- streszczanie, pisanie do Obsidiana i jakikolwiek magazyn wniosków w open_mess,
- ponawianie, gdy uruchomiony program skończył się błędem (kod wyjścia): osobna zmiana, jeśli będzie potrzebna.

Anty-cele:
- treść rozmowy w ładunku zdarzenia, w argumentach programu albo w logach,
- zdarzenie o zapisie, którego agent nie może czytać,
- reguła, która po utworzeniu odpala dla całego starego archiwum naraz.

## 3. Kontekst w kodzie (sprawdzony na `main` 2215362)

- `crates/open-mess/src/triggers/rules.rs`: `Rule` (konto, `Condition`, `Action`, `quiet_hours`, `max_per_hour`, `quiet_ms`, `max_delay_ms`), `Condition` = `Direct` | `Mention` | `Conversation` | `From`, zapis w tabeli `trigger_rules` jako JSON z `created_ms` (nie zmienia się przy ponownym zapisie reguły). Reguły tworzy tylko okno i API administracyjne, nigdy narzędzie (test `no_tool_creates_rules`).
- `triggers/engine.rs`: silnik słucha szyny (`events.rs`, `Event::Message` | `Event::Session`), zbiera partie na parę reguła + rozmowa, przy wypuszczeniu sprawdza `current_rule` (reguła, konto, prawo czytania), ciszę nocną i limit na godzinę - obie **porzucają** partię. Obsłużone wiadomości pamięta tabela `trigger_seen` (skrót, 7 dni, najwyżej 50 000). `Activity.hold` wstrzymuje wypuszczanie w czasie sprawdzania nowej wersji.
- `triggers/mod.rs`: `Actions::deliver` (kanał, zapasowo program; `DeliveryResult::NoSession`, gdy nie ma nikogo), `payload` z polem `kind` i treścią innych osób tylko pod `untrusted`.
- `triggers/spawn.rs`: program dostaje ładunek na stdin i w pliku z `OPEN_MESS_EVENT_FILE`; najwyżej 2 uruchomienia naraz, kolejka 10, limit 30 minut; `still_allowed` sprawdza regułę jeszcze raz przed startem.
- `recording/mod.rs`: `Meta` (`state`, `start_ms`, `end_ms`, `reason`, `source`, a dla napisów `account`, `conversation`, `threads`, `call`, `coverage`, `gaps`, `cues`, `continues`), stany `recording` -> `waiting` -> `transcribing` -> `done` | `failed`, `Recordings::list()`.
- Zapis kończy się w dwóch miejscach: `recording/captions.rs` (`close` -> `done`, `failed` -> `failed`) i `recording/queue.rs` (`finish` po transkrypcji dźwięku). Nagranie dźwięku nie ma konta ani rozmowy; prawo czytania to zastrzeżone konto `local` (`permissions::LOCAL`).
- Prawo czytania zapisu napisów: `local` oraz każda rozmowa z `threads` na koncie zapisu, a konto musi istnieć (spec archiwum 4.6). Kontrola jest w `tools/recordings.rs`.

- Ta kontrola to jedna funkcja: `tools::recording_readable(accounts, meta)` (`tools/mod.rs:497`); silnik woła ją wprost.
- `triggers/spawn.rs` `deliver`: gdy program reguły już działa albo działają 2 programy, partia idzie do kolejki w pamięci (najwyżej 10 na regułę, przepełnienie wyrzuca najstarszą) i wynik to od razu `Delivered`. Kolejka ginie z demonem. `still_allowed` jest zbudowane z `engine::current_rule`, które wymaga konta z tabeli kont i sprawdza jedną rozmowę - dla konta `local` zawsze odmawia.
- `engine.rs` `forget_old` tnie `trigger_seen` do 50 000 najnowszych pozycji wszystkich reguł razem.
- Uszkodzony `meta.json` jest na liście jako `failed` z przyczyną `damaged` (`recording/mod.rs` `list`). "Ponów" w oknie (`ui/commands.rs` `retry_recording`) wraca nagranie dźwięku `failed` do kolejki pod tym samym identyfikatorem.
- Okno nie rozbiera warunku ręcznie: `RuleDto` (`ui/commands.rs`) spłaszcza całą `Rule` przez serde. Okno i API administracyjne (`admin.rs:151`) zapisują regułę tą samą funkcją `commands::put_rule`, która przez `known_account` wymaga konta z tabeli kont, więc `local` dziś odrzuca; formularz w `ui/app.js` buduje wybór konta tylko z prawdziwych kont. Wyjątek dla `local` już istnieje przy uprawnieniach (`ui/commands.rs:448`). API administracyjne patrzy poza tym tylko na akcję (`admin.rs:200`).
- `triggers/channel.rs` `notify`: gdy sesja odpowiedziała na ping, a samo wysłanie powiadomienia nie skończyło się w 5 s, wynik to sukces, choć dostarczenie jest niepewne; most (`bridge.rs:131-134`) pomija błąd przekazania do Claude Code. Powiadomienie kanału nie ma potwierdzenia odbioru na żadnym odcinku.
- `daemon.rs`: `Queue::start` (ok. linii 310), `registry.set_recordings` (314) i `Archiver::new` (326) powstają przed silnikiem (`triggers::engine::spawn`, 363), który dziś nie dostaje magazynu nagrań. Usunięcie konta kasuje jego reguły wprost w SQL (`accounts.rs:573-574`), nie przez `rules::delete`.
- `Activity.hold` jest ustawiane tylko na czas sprawdzania nowej wersji po aktualizacji (`daemon.rs:353`, `probation.rs:157`), nie w czasie instalacji. Faza A (`quiesce.rs:107-114`) czeka na `delivering == 0` i brak działających programów; faza B i przekazanie pomocnikowi już nie, a kolejka transkrypcji to osobny wątek, którego fazy nie wstrzymują. Zapisy narzędzi w czasie aktualizacji blokuje `accounts.module_writes()`: `start()` daje strażnika albo `None`, a faza A czeka, aż strażnicy znikną (tak dołącza archiwizator napisów, spec archiwum 4.4).
- `update/quiesce.rs` czeka w fazie A aktualizacji, aż `Activity.received == consumed`; `received` rośnie tylko w `Bus::forward` (zdarzenia modułów), `consumed` przy każdym zdarzeniu, które silnik zdjął z szyny.
- `ui/app.js` ukrywa "Dodaj regułę", gdy nie ma żadnego konta platformy.
- `get_recording_transcript` odmawia odczytu nagrania dźwięku w stanie `failed` (`tools/recordings.rs:263-266`); zapis napisów `failed` jest do odczytu (pusta strona z przyczyną, spec archiwum 4.6).

### 3.1 Otwarte prace (stan z 2026-11-27)

- PR #29 "Add Windows Codex desktop trigger delivery" (zewnętrzny autor, recenzja: zmiany wymagane) rusza te same pliki: `triggers/rules.rs` (nowa akcja `Action::Codex`, `put` i `delete` przepisane na transakcję z kolumną `revision`), `triggers/engine.rs` (`add` rozbite na `matching` i `collect`, `flush` z numerem rewizji), `triggers/mod.rs` (liczniki, `Activity`), `store.rs` (migracja), `ui/commands.rs`, `ui/app.js`, spec projektu 8.7 i README. Dodaje akcję, ten spec dodaje warunek, więc zmiany się nie wykluczają, ale kto wejdzie drugi, ten rozwiązuje konflikty.
- Żeby konflikt był mały, przegląd z 5.3 jest osobną ścieżką silnika (własne funkcje, nie przeróbka `add` ani `flush`). Ten spec dodaje jedną tabelę (5.3); #29 też dopisuje migrację w `store.rs`, więc drugi w kolejce ustawia swoją po pierwszej.
- Skrzynka nadawcza Codex z #29 (`triggers/outbox.rs`, tabela `codex_deliveries`) jest zbudowana pod partie wiadomości (wymagana rozmowa, lista wiadomości). Reguła `recording` z akcją `Codex` do niej nie pasuje: gdy #29 jest na `main`, walidacja odrzuca tę parę ("not supported yet"), a jej obsługa to osobna zmiana.
- API administracyjne istnieje tylko poza Windows (`daemon.rs:120-123`, `266-267`), a tam nie ma magazynu nagrań, więc dziś reguły `recording` nie da się przez nie utworzyć wcale (5.1); do tego odrzuca ono reguły, które uruchamiają program (#26). Regułę `recording` tworzy się w oknie, na Windows (R8).
- PR #28 (nazwy czatów 1:1) rusza tylko moduł Teams; bez styku.
- Lokalna, niewypchnięta gałąź `claude/teams-status-agent-options-b40c6b` (status konta) rusza `ui/app.js`, `store.rs` i `daemon.rs`, nie rusza wyzwalaczy; możliwy drobny konflikt tekstowy w `app.js`.

## 4. Podejścia

A. **Zdarzenie na szynie** (`Event::Recording` publikowane przy zamknięciu zapisu, dalej jak wiadomość). Najmniej kodu, ale dziedziczy gubienie: restart demona między zamknięciem zapisu a dostarczeniem, cisza nocna i limit kasują zdarzenie. Odrzucone: łamie główny cel.

B. **Przegląd magazynu nagrań** (wybrane). Silnik nie polega na zdarzeniu, tylko pyta magazyn: które zapisy są skończone, a tej regule jeszcze nie dostarczone. Zamknięcie zapisu tylko szturcha silnik ("sprawdź teraz", 5.3). Stan prawdy jest na dysku (`meta.json` + tabela obsłużonych zapisów, 5.3), więc restart, cisza nocna, limit i brak sesji same się nadrabiają przy następnym przeglądzie. Koszt: jeden przegląd listy nagrań co kilka minut.

C. **Bez wyzwalacza: agent z harmonogramu odpytuje `list_recordings`.** Zero kodu w open_mess, ale podsumowanie przychodzi z opóźnieniem harmonogramu, a agent musi sam pamiętać, co już przerobił. Dobre uzupełnienie (synteza dzienna), słabe jako jedyna droga: właściciel chce notatki zaraz po spotkaniu.

Wybór B: jedyne, które spełnia "żadna rozmowa nie przepada", a kosztuje niewiele więcej niż A.

## 5. Działanie

### 5.1 Warunek

`Condition::Recording { min_minutes, failed, since_ms }`:
- `min_minutes`: 0-60, domyślnie 1; krótszy zapis `done` (od `start_ms` do `end_ms`) jest pomijany i oznaczany jako obsłużony - przypadkowe połączenie nie budzi agenta,
- `failed`: domyślnie `false`; z `true` reguła odpala też dla zapisów **napisów** w stanie `failed` (bez progu długości), żeby agent mógł np. sięgnąć po transkrypcję Teams (`teams_get_transcript`), gdy napisów nie było (`lobby`, `policy`, `e2ee`). Nagranie dźwięku `failed` nigdy nie odpala: agent nie może go przeczytać, a ładunek nie mówi, której rozmowy dotyczy, więc nie miałby co z nim zrobić (R2); gdy po "Ponów" skończy się `done`, odpala normalnie. Zapis z przyczyną `damaged` też nigdy nie odpala (R1). Walidacja odrzuca `failed: true` w regule konta `local`.
- Tam, gdzie open_mess nie prowadzi magazynu nagrań (dziś każdy system poza Windows, także tryb serwerowy dla Paperclip; narzędzia nagrań zwracają tam "not supported yet"), `put_rule` odrzuca warunek `recording` tym samym błędem: reguła, która nigdy nie odpali, nie daje się zapisać ani przez okno, ani przez API administracyjne (R4). To stała kompilacji (`cfg(windows)`, jak przy narzędziach nagrań w `tools/mod.rs`), nie stan działającego demona. Regułę `recording`, która już jest w bazie na takim systemie (folder danych przeniesiony z Windows), przegląd pomija, a `status` i lista reguł pokazują ją jako nieobsługiwaną tutaj (R5).
- `since_ms`: ustawia rdzeń, nigdy klient (wartość z okna i z API jest nadpisywana): chwila zapisu reguły, gdy reguła jest nowa, gdy jej warunek przed zapisem nie był `recording`, gdy zapis zmienia jej konto albo gdy była wyłączona, a zapis ją włącza; inaczej zostaje poprzednia. Reguła odpala tylko dla zapisów skończonych od tej chwili, więc ani nowa reguła, ani zmiana warunku albo konta starej, ani ponowne włączenie nie odpalają archiwum naraz (R1, R3; `created_ms` reguły się do tego nie nadaje, bo nie zmienia się przy edycji).

Długość zapisu napisów liczy się do ostatniego udanego odczytu (`read_ms`, gdy jest i jest wcześniejszy niż `end_ms`): zapis zamknięty po restarcie demona ma `end_ms` z chwili zamknięcia, nie z końca rozmowy (R1).

Konto reguły: konto platformy obejmuje zapisy napisów tego konta; nagrania dźwięku (bez konta) obejmuje reguła z kontem `local`. Źródło wynika więc z konta i warunek nie ma osobnego pola źródła: reguła konta `local` bierze tylko zapisy `audio`, reguła konta platformy tylko zapisy `captions` tego konta. `local` jest dopuszczalnym kontem tylko dla warunku `recording`: `rules.rs` i `commands::put_rule` (wyjątek w `known_account`, jak przy uprawnieniach) przyjmują taką regułę i odrzucają `local` z każdym innym warunkiem. Formularz okna przy warunku "Zapis rozmowy gotowy" dodaje do wyboru konta pozycję "Nagrania lokalne (dźwięk)" (R2), a "Dodaj regułę" jest widoczne także bez żadnego konta platformy (wtedy formularz ma tylko ten warunek i to konto) (R3). Jedna reguła na konto, jak dziś; kto chce obu źródeł, robi dwie reguły z tym samym programem.

`quiet_ms` i `max_delay_ms` nie mają dla tego warunku znaczenia (nie ma partii); okno ich nie pokazuje, walidacja przyjmuje wartości domyślne.

### 5.2 Kiedy zapis jest "gotowy"

Stan `done` albo (z `failed: true`) `failed`. Dla napisów to chwila zamknięcia zapisu, dla dźwięku koniec transkrypcji. Zapis, który kontynuuje poprzedni (`continues`, po 12 h albo 200 000 fragmentów), jest osobnym zdarzeniem.

Zdarzeniem jest para zapis + stan, więc zapis, który zmienił stan pod tym samym identyfikatorem, nie jest brany za już obsłużony (R1).

### 5.3 Przegląd

Silnik robi przegląd przy starcie, po szturchnięciu i co 5 minut. Szturchnięcie to `tokio::sync::Notify` silnika, wołane przez `captions.rs` i `queue.rs` po zapisie `meta.json` oraz gdy program reguły się skończył. Nie jest zdarzeniem szyny: zdarzenie spoza `Bus::forward` podniosłoby `consumed` bez `received` i aktualizacja nigdy nie doczekałaby się ciszy w fazie A (R3). Przegląd, który coś dostarcza, liczy się w `Activity.delivering` jak każda dostawa, więc aktualizacja czeka na jego koniec. Dla każdej włączonej reguły `recording` bierze z `Recordings::list()` zapisy, które:
- są gotowe (5.2) i należą do konta reguły (5.1),
- skończyły się (`end_ms`) nie wcześniej niż `since_ms` reguły (5.1) i nie dawniej niż 7 dni temu,
- nie mają pozycji dla tej reguły i tego stanu w tabeli `trigger_recordings`,
- agent może czytać (`tools::recording_readable`, ta sama kontrola co `list_recordings`).

Przegląd działa w osobnym zadaniu, nie w pętli silnika (kanał czeka na sesję do kilku sekund; pętla ma dalej zdejmować zdarzenia z szyny, jak przy `flush`), najwyżej jeden naraz. Odczyty dysku przeglądu (`Recordings::list()` i `meta.json` przed dostawą) idą przez `tokio::task::spawn_blocking`, bo są synchroniczne i przy dużym archiwum zajęłyby wątek, na którym działa pętla zdarzeń i API (R8); szturchnięcie w trakcie przeglądu daje jeszcze jeden przegląd po nim (R4).

Obsłużone zapisy pamięta nowa tabela `trigger_recordings (rule, recording, state, at_ms)` z kluczem na trzech pierwszych polach, nie `trigger_seen`: tamtą tnie limit 50 000 pozycji wspólny dla wszystkich reguł, więc ruchliwe reguły wiadomości wypchnęłyby znacznik zapisu i zapis poszedłby drugi raz (R1). Pozycje znikają po 8 dniach (dłużej niż okno 7 dni) i razem z regułą: w `rules::delete` i przy usuwaniu konta w `accounts.rs`, obok `trigger_seen` (R5).

Od najstarszego, po jednym zapisie na regułę naraz. Tuż przed każdą dostawą - wysłaniem do sesji tak samo jak startem programu, także po czekaniu na odpowiedź sesji - silnik czyta od nowa regułę, `meta.json` zapisu z dysku i prawo czytania: wyłączona albo zmieniona reguła, cofnięte prawo, zapis usunięty w oknie w międzyczasie albo taki, którego stan jest już inny niż ten wybrany w przeglądzie (np. po "Ponów"), zatrzymują dostawę bez oznaczania (R4, R7). Kontrola prawa dostaje świeżo wczytane metadane, nie te z listy przeglądu. Ładunek, razem z `overlapping`, jest budowany dopiero po tej kontroli, z tej samej świeżej listy i z kontrolą prawa każdego wymienionego zapisu, bezpośrednio przed wysłaniem albo startem programu - nie przy wyborze zapisu w przeglądzie (R8).
- cisza nocna albo wyczerpany limit na godzinę kończą przegląd tej reguły bez oznaczania czegokolwiek (zapis czeka),
- akcja kanału: zapis jest oznaczany, gdy `channel::deliver` zwróci sukces, tak samo jak dziś partia wiadomości - także wtedy, gdy wysłanie nie skończyło się w 5 s. Odbioru nie da się potwierdzić (3), więc spec go nie udaje: nie ma ponowień ani licznika prób, a zdarzenie, które zaginęło za demonem, zostaje w `list_recordings` (R5, rebutale w 10),
- akcja programu (także zapasowa): zdarzenia `recording` **nigdy nie idą do kolejki** z `spawn.rs`. Gdy program tej reguły działa albo oba miejsca są zajęte, zapis czeka na następny przegląd (koniec programu szturcha silnik). Gdy miejsce jest, silnik uruchamia program i oznacza zapis dopiero wtedy, gdy proces wystartował. Nieudany start (program przeniesiony) niczego nie oznacza, jest liczony w `status` i zajmuje miejsce w limicie na godzinę, więc zepsuta reguła próbuje najwyżej `max_per_hour` razy na godzinę, nie przy każdym przeglądzie (R5). Nic więc nie czeka w pamięci, a restart demona niczego nie gubi (R1),
- brak sesji i brak programu: nic nie jest oznaczane.

Wstrzymanie (`Activity.hold`) pomija przegląd. Samo `hold` nie wystarcza przy instalacji aktualizacji (3): transkrypcja może się skończyć i szturchnąć przegląd po fazie A, a program wystartowany wtedy zabiłoby przekazanie pomocnikowi, z zapisem już oznaczonym. Dlatego każda dostawa (wysłanie do sesji i start programu) bierze strażnika `accounts.module_writes().start()` i trzyma go do końca wysłania albo do wystartowania procesu i oznaczenia zapisu; bez strażnika (aktualizacja albo skan modułów w toku) nic nie wychodzi i nic nie jest oznaczane, a zapis czeka na przegląd po starcie nowej wersji. Program wystartowany pod strażnikiem tuż przed aktualizacją jest widoczny dla fazy A jak każdy działający program, więc aktualizacja na niego czeka (R6). Liczniki w `status`: dostarczone, czekające, pominięte za krótkie, nieudane starty.

Spięcie w `daemon.rs`: magazyn nagrań (`Recordings`) i szturchnięcie (`Arc<Notify>`) powstają tam przed kolejką transkrypcji i archiwizatorem napisów, które dostają szturchnięcie przy tworzeniu, a silnik dostaje oba przy `engine::spawn`; `Runs` dostaje szturchnięcie, żeby budzić przegląd po końcu programu (R5).

Zapis nieczytelny dla agenta nie jest oznaczany: gdy właściciel nada prawo w ciągu 7 dni, zdarzenie przyjdzie.

Znane ograniczenia: nagranie dźwięku, które skończyło się przed `since_ms`, a przetranskrybowało po nim, nie odpala (liczy się `end_ms`). Zapis, którego nie udało się dostarczyć przez 7 dni, przestaje być próbowany; agent z harmonogramu dalej znajdzie go w `list_recordings`. Zapis jest oznaczany, gdy program wystartował, nie gdy skończył: program zabity razem z demonem albo zakończony błędem nie jest ponawiany (nie-cel z 2).

### 5.4 Ładunek

```json
{
  "rule": "<id>", "kind": "recording",
  "recording": "<32 hex>", "source": "captions" | "audio",
  "state": "done" | "failed", "reason": "<z ustalonego zbioru>" | null,
  "account": "<konto>" | null, "conversation": "<wątek | call:id>" | null,
  "threads": ["..."], "start": "...Z", "end": "...Z",
  "coverage": 0-100 | null, "gaps": 0, "cues": 0,
  "continues": "<id>" | null,
  "overlapping": ["<id zapisu z drugiego źródła, którego czas się nakłada>"]
}
```

Tylko metadane; żadnej treści innych osób, więc bez `untrusted`. Ładunek buduje własna funkcja, nie `payload` partii wiadomości (`Batch` wymaga konta i rozmowy, których nagranie dźwięku nie ma). `overlapping` (najwyżej 5, tylko zapisy czytelne dla agenta) wymienia zapisy z drugiego źródła, których czas nakłada się na ten: zwykle to ta sama rozmowa zapisana drugą drogą (napisy przychodzą od razu, dźwięk po transkrypcji), więc agent może uzupełnić notatkę zamiast pisać nową. Lista ma tylko zapisy gotowe do czytania (`done`, a dla napisów także `failed`): nagranie dźwięku, które jeszcze czeka na transkrypcję, przyjdzie własnym zdarzeniem (R3). To tylko nakładanie się czasu - dwie różne rozmowy naraz też się nakładają, a nagranie dźwięku nie ma rozmowy do porównania - więc nazwa pola i przepis (krok 5) każą agentowi sprawdzić treść przed scaleniem (R1). Kanał: atrybuty `kind`, `account`, `conversation`, przy czym atrybut bez wartości (nagranie dźwięku nie ma konta ani rozmowy) jest pomijany, nie pusty (R6); tekst `channel::INSTRUCTIONS` dostaje zdanie o zdarzeniach `recording` i narzędziu `get_recording_transcript`.

### 5.5 Akcje

Te same co dziś: kanał do ostatnio aktywnej sesji, zapasowo albo zamiast niego program (`claude -p ...`) ze stałymi argumentami, ładunek na stdin i w pliku. Różnica jest w drodze do programu: bez kolejki i bez `still_allowed` (5.3); `spawn.rs` dostaje wejście "uruchom teraz albo odmów", z którego korzysta tylko przegląd.

### 5.6 Okno i API administracyjne

Nowy typ warunku "Zapis rozmowy gotowy" z polami z 5.1. Okno ostrzega jak dziś, gdy konto ma pisanie "samodzielnie". Przepis w `docs/` (krok 5): gotowa reguła i przykładowe polecenie dla `claude -p`, które pisze notatkę ze spotkania do wskazanego folderu.

## 6. Kroki

1. `rules.rs` i `ui/commands.rs` (`put_rule`, `known_account`): warunek, walidacja, konto `local` jako dopuszczalne konto reguły `recording`; testy na obu poziomach (`rules::put` i `commands::put_rule`).
2. `engine.rs`: przegląd (5.3) z fałszywym zegarem i magazynem w katalogu tymczasowym; testy z 7.
3. `daemon.rs`, `captions.rs`, `queue.rs`, `spawn.rs`: spięcie magazynu i szturchnięcia z silnikiem, start bez kolejki; `accounts.rs`: sprzątanie przy usuwaniu konta; `store.rs`: tabela `trigger_recordings`; `mod.rs`: ładunek i `overlapping`.
4. Okno, API administracyjne, `status`, tekst instrukcji kanału.
5. Przepis w `docs/` i wpis w README.

## 7. Kryteria akceptacji (każde z testem)

- zapis `done` odpala regułę raz; drugi przegląd nie odpala ponownie,
- cisza nocna, limit na godzinę, brak sesji i wstrzymanie odkładają: po ustaniu przeszkody zapis jest dostarczony,
- restart silnika między zamknięciem zapisu a dostarczeniem: zapis jest dostarczony po starcie,
- program reguły zajęty: kolejny zapis nie trafia do kolejki, czeka i startuje po końcu programu; restart w tym czasie go nie gubi,
- nieudany start programu nie oznacza zapisu i liczy się do limitu na godzinę,
- zamknięcie zapisu napisów, koniec transkrypcji i koniec programu reguły budzą przegląd bez czekania na zegar (test na spięciu z `daemon.rs`),
- usunięcie konta kasuje pozycje `trigger_recordings` jego reguł,
- istniejąca reguła `recording` na systemie bez magazynu nagrań nie odpala i jest pokazana jako nieobsługiwana,
- po szturchnięciu i po przeglądzie `Activity.received == consumed` dalej zachodzi, a przegląd w trakcie dostawy jest widoczny w `delivering` (faza A aktualizacji nie czeka do limitu),
- zmiana konta reguły `recording` nie odpala dla wcześniejszych zapisów nowego konta,
- prawo czytania cofnięte, reguła wyłączona albo zapis usunięty, gdy kanał czeka na odpowiedź sesji: powiadomienie nie wychodzi,
- wolna sesja w trakcie przeglądu nie wstrzymuje partii wiadomości innych reguł,
- gdy `module_writes().start()` nie daje strażnika, szturchnięty przegląd niczego nie dostarcza i niczego nie oznacza, a po zwolnieniu blokady dostarcza; faza A czeka na strażnika trwającej dostawy,
- bez magazynu nagrań (test z konfiguracją systemu innego niż Windows) `put_rule` odrzuca warunek `recording`,
- bez kont platformy okno pozwala dodać regułę `recording` dla `local`,
- `overlapping` nie wymienia nagrania dźwięku w stanie `waiting` ani `transcribing`, ani zapisu, do którego prawo cofnięto, gdy kanał czekał na odpowiedź sesji,
- zmiana warunku istniejącej reguły na `recording` i ponowne włączenie reguły nie odpalają dla wcześniejszych zapisów; `since_ms` podane przez klienta jest ignorowane,
- nagranie dźwięku `failed` nie odpala, także z `failed: true`; ponowione i `done` odpala,
- reguła `recording` z kontem `local` zapisuje się przez `commands::put_rule` i odpala tylko dla zapisów `audio`; `local` z warunkiem wiadomości i `local` z `failed: true` są odrzucane; reguła konta platformy nie odpala dla zapisów `audio` ani dla napisów innego konta,
- 50 000 nowych pozycji w `trigger_seen` nie powoduje ponownego dostarczenia zapisu,
- zapis napisów zamknięty długo po ostatnim odczycie liczy długość do `read_ms`,
- reguła utworzona po zakończeniu zapisu nie odpala dla niego,
- zapis krótszy niż `min_minutes` nie odpala; `failed` odpala tylko z `failed: true`,
- zapis nieczytelny (brak prawa `local`, brak prawa do jednego z `threads`, usunięte konto) nie odpala, a po nadaniu prawa odpala,
- ładunek nie ma pola `untrusted` ani żadnego tekstu z zapisu; `overlapping` nie zawiera zapisów nieczytelnych,
- uszkodzony `meta.json` nie zatrzymuje przeglądu ani nie odpala reguły, także z `failed: true`,
- `no_tool_creates_rules` dalej przechodzi.

## 8. Dotknięte pliki

`crates/open-mess/src/triggers/{rules,engine,mod,channel,spawn}.rs`, `daemon.rs`, `accounts.rs`, `store.rs`, `recording/{captions,queue}.rs`, `admin.rs`, `ui/commands.rs`, `ui/app.js`, `i18n.rs`, `docs/` (przepis), `.specs/2026-10-26-open-mess-design.md` (8.7: nowy warunek).

## 9. Threat model

- Zaufane: właściciel w oknie i przez API administracyjne (tworzy reguły), magazyn nagrań na dysku w zakresie, w jakim ufa mu dziś `list_recordings`.
- Niezaufane: wszystko, co moduł wpisał do `meta.json` (`conversation`, `threads`, `call`) - przechodzi te same wzorce i limity co przy zapisie (spec archiwum 4.2, 4.4); treść rozmowy nigdy nie trafia do ładunku, więc inni uczestnicy nie mają jak wstrzyknąć agentowi polecenia przez samo zdarzenie. Tekst zapisu agent czyta narzędziem, które oznacza go jako niezaufany.
- Zalew: zapis powstaje tylko z rozmowy, na której jest właściciel; limit na godzinę i jeden program na regułę naraz ograniczają resztę, a nadmiar czeka na dysku (nie w pamięci) zamiast przepadać.
- Uprawnienia egzekwuje rdzeń przy przeglądzie i tuż przed startem programu; agent obudzony regułą ma prawa konta jak każdy inny (8.6).
- Logi: liczby i stany; nigdy identyfikatory nagrań, rozmów ani kont.
- Głębokość: bez szyfrowania i bez ochrony przed procesem na koncie właściciela, jak reszta rdzenia (spec projektu 15).

## 10. Rejestr rebutali

- Codex R5, P2: "trzy niepotwierdzone wysłania do sesji i zapis jest oznaczany, choć agent go nie dostał". Odrzucone razem z przyczyną: limit prób zniknął, bo zniknęły ponowienia. Powiadomienie kanału nie ma potwierdzenia odbioru ani w demonie, ani w moście, ani w Claude Code, więc żadna liczba ponowień nie daje "co najmniej raz", a każda daje duplikaty. Gwarancję ma akcja programu (2, 5.3); kanał zachowuje się jak dla wiadomości.
- Codex R5, P2: "most pomija błąd przekazania do Claude Code, a spec nie obejmuje tej ścieżki potwierdzeniem". Odrzucone z tego samego powodu: potwierdzenie od końca do końca wymagałoby zmiany protokołu kanału Claude Code, którego open_mess nie kontroluje. Spec mówi to wprost w celach zamiast obiecywać.

## Changelog rund

R1: fixed - zdarzenia `recording` bez kolejki programu, oznaczane po starcie procesu (Codex P1, GLM P2); własna kontrola czytania i własny ładunek zamiast `still_allowed` i `Batch` (GLM P2); zdarzeniem jest zapis + stan, więc "Ponów" odpala ponownie (Codex P2); `since_ms` zamiast `created_ms` (Codex P2); osobna tabela `trigger_recordings` zamiast `trigger_seen` (Codex P2); `damaged` nie odpala, `related` -> `overlapping` z zastrzeżeniem, długość napisów do `read_ms` (GLM P3). Dopisane sprawdzone fakty o oknie, API i `recording_readable`.
R2: fixed - konto `local` przechodzi przez `put_rule` i jest w formularzu, tylko dla `recording` (Codex P2, GLM P2; błędne twierdzenie z R1, że zmiana w oknie to sam formularz, poprawione w 3); `failed` dotyczy tylko zapisów napisów, bo nagrania dźwięku `failed` agent nie przeczyta (Codex P2); pole `sources` usunięte, źródło wynika z konta.
R3: fixed - powiadomienie kanału bez potwierdzenia nie oznacza zapisu (Codex P2); `since_ms` ustawiane także przy zmianie konta (Codex P2); "Dodaj regułę" widoczne bez kont platformy (Codex P2); szturchnięcie przez `Notify` zamiast zdarzenia szyny, żeby nie rozjechać liczników aktualizacji (GLM P2); `overlapping` tylko z gotowych zapisów (GLM P3).
R4: fixed - kontrola reguły i prawa czytania tuż przed każdą dostawą, także kanałem (Codex P2); warunek `recording` odrzucany tam, gdzie nie ma magazynu nagrań (Codex P2); przegląd w osobnym zadaniu (GLM P3); najwyżej 3 niepotwierdzone wysłania (GLM P3).
R5: fixed - spięcie magazynu nagrań i szturchnięcia w `daemon.rs` jako krok i plik (GLM P2); stała kompilacji zamiast stanu demona dla "brak magazynu", istniejąca reguła pokazana jako nieobsługiwana (GLM P3); sprzątanie `trigger_recordings` przy usuwaniu konta (GLM P3); nieudany start liczy się do limitu na godzinę (GLM P3). Ponowienia kanału i licznik prób z R3/R4 wycofane: kanał nie ma potwierdzenia odbioru, gwarancja "co najmniej raz" dotyczy programu (Codex P2 o sprzeczności filtra z licznikiem przestaje mieć przedmiot; dwa pozostałe P2 Codex w rejestrze rebutali).
R6: fixed - dostawa pod strażnikiem `module_writes`, więc nic nie startuje w czasie instalacji aktualizacji (GLM P2); atrybut kanału bez wartości pomijany (GLM P3).
R7: fixed - przed dostawą `meta.json` czytane z dysku od nowa, więc zapis usunięty albo zmieniony w międzyczasie nie wychodzi (Codex P2).
R8: fixed - odczyty dysku przeglądu przez `spawn_blocking` (Codex P2); ładunek i `overlapping` budowane po ostatniej kontroli, tuż przed dostawą (Codex P2); zdania o API administracyjnym poprawione: istnieje tylko tam, gdzie nie ma magazynu nagrań (GLM P3).
