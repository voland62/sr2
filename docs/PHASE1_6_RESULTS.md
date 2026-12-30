# КП-5. Полная матрица от 30 декабря 2026 года

[Разбор результатов и ограничения](PHASE1_6_BENCHMARK.md) · [Команды стенда](cli.md)

Ревизия `abc8a15`, каталог `target/test-artifacts/p2p/kp5-accept/final/kp5-matrix-all-1798599586601-33766`. Завершились 58 из 60 конфигураций. Два запуска с `poor/netem` не дошли до начала матча. Итог матрицы — **FAIL**. Проверено 32 из 33 пар Lockstep и Rollback.

Времена указаны в мс. DC — прямое управление, RTS — разовый приказ, Conf — подтверждение. В столбцах d/W/H указаны задержка ввода, окно прогноза и история в тиках. Приведён худший p95 отдельного пира среди повторов. Для A-PAIR он выбран среди обоих режимов. Corr показывает корректность прогона, Budget — соблюдение предварительного бюджета, Ref P1.5 — допуски reference. STRESS обозначает профиль вне основного бюджета. Данные об истории приблизительны.

| Cell | Status | Provider/Sync | Peers/Units | Hz/FPS | d/W/H | Profile/Imp | Corr | Budget | Ref P1.5 | DC p95 (ms) | RTS p95 (ms) | Conf p95 (ms) | Step+Save p95 (ms) | Replay p95 (ms) | Hist (KiB) | TX (KiB/s) |
|---|---|---|---:|---:|---:|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| A-REF-2p-30hz | completed | reference/state-sync | 2/2 | 30/60 | 0/0/32 | local/none | PASS | PASS | FAIL | 33.5 | 27.4 | N/A | 0.10 | N/A | 23.0 | 0.6 |
| A-PAIR-2p-30hz-d1-w4 | completed | lightyear/rollback | 2/2 | 30/60 | 1/4/32 | local/none | PASS | PASS | N/A | 69.4 | 63.3 | 69.4 | 1.93 | N/A | 35.8 | 3.3 |
| B-RB-15hz-d1-w4-h32 | completed | lightyear/rollback | 2/2 | 15/60 | 1/4/32 | normal/app | PASS | OVER | N/A | 134.0 | 130.2 | 162.3 | 1.73 | 1.43 | 36.7 | 3.6 |
| B-LS-15hz-d1-w0-h32 | completed | lightyear/lockstep | 2/2 | 15/60 | 1/0/32 | normal/app | PASS | OVER | N/A | 167.0 | 161.7 | 167.0 | 1.62 | N/A | 6.8 | 2.5 |
| B-RB-30hz-d1-w4-h32 | completed | lightyear/rollback | 2/2 | 30/60 | 1/4/32 | normal/app | PASS | PASS | N/A | 69.3 | 62.8 | 130.9 | 1.64 | 2.38 | 38.1 | 4.3 |
| B-LS-30hz-d1-w0-h32 | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | normal/app | PASS | OVER | N/A | 1113.4 | 814.5 | 1113.4 | 1.53 | N/A | 9.1 | 4.9 |
| B-RB-60hz-d1-w4-h32 | completed | lightyear/rollback | 2/2 | 60/60 | 1/4/32 | normal/app | PASS | PASS | N/A | 52.0 | 47.1 | 111.7 | 1.58 | 4.21 | 40.2 | 7.3 |
| B-LS-60hz-d1-w0-h32 | completed | lightyear/lockstep | 2/2 | 60/60 | 1/0/32 | normal/app | PASS | OVER | N/A | 6880.2 | 5079.0 | 6880.2 | 1.53 | N/A | 8.5 | 4.9 |
| B-RB-30hz-d0-w4-h32 | completed | lightyear/rollback | 2/2 | 30/60 | 0/4/32 | normal/app | PASS | PASS | N/A | 36.1 | 30.0 | 128.7 | 1.67 | 3.13 | 36.6 | 4.3 |
| B-LS-30hz-d0-w0-h32 | completed | lightyear/lockstep | 2/2 | 30/60 | 0/0/32 | normal/app | PASS | OVER | N/A | 7095.5 | 5279.0 | 7095.5 | 1.58 | N/A | 7.6 | 3.9 |
| B-RB-30hz-d2-w4-h32 | completed | lightyear/rollback | 2/2 | 30/60 | 2/4/32 | normal/app | PASS | OVER | N/A | 102.2 | 95.4 | 135.7 | 1.79 | 1.49 | 37.0 | 3.7 |
| B-LS-30hz-d2-w0-h32 | completed | lightyear/lockstep | 2/2 | 30/60 | 2/0/32 | normal/app | PASS | OVER | N/A | 132.9 | 128.5 | 132.9 | 1.53 | N/A | 7.7 | 4.1 |
| B-RB-30hz-d1-w8-h32 | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | normal/app | PASS | PASS | N/A | 68.5 | 63.7 | 126.5 | 1.62 | 2.42 | 36.4 | 4.3 |
| B-RB-30hz-d1-w4-h16 | completed | lightyear/rollback | 2/2 | 30/60 | 1/4/16 | normal/app | PASS | PASS | N/A | 70.2 | 61.5 | 126.5 | 1.69 | 2.40 | 19.8 | 4.3 |
| C-RB-30hz-local | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | local/none | PASS | PASS | N/A | 68.9 | 62.5 | 68.9 | 1.70 | N/A | 35.7 | 3.3 |
| C-LS-30hz-local | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | local/none | PASS | PASS | N/A | 69.1 | 62.8 | 69.1 | 1.64 | N/A | 6.6 | 3.3 |
| C-REF-30hz-local | completed | reference/state-sync | 2/2 | 30/60 | 0/0/32 | local/none | PASS | PASS | PASS | 32.4 | 27.0 | N/A | 0.10 | N/A | 23.0 | 0.6 |
| C-RB-30hz-good | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | good/app | PASS | PASS | N/A | 68.9 | 63.3 | 85.8 | 1.62 | 1.54 | 36.1 | 3.3 |
| C-LS-30hz-good | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | good/app | PASS | OVER | N/A | 86.1 | 79.7 | 86.1 | 1.57 | N/A | 6.8 | 4.2 |
| C-REF-30hz-good | completed | reference/state-sync | 2/2 | 30/60 | 0/0/32 | good/app | PASS | PASS | FAIL | 33.1 | 27.4 | N/A | 0.12 | N/A | 23.0 | 0.6 |
| C-RB-30hz-normal | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | normal/app | PASS | PASS | N/A | 68.7 | 63.9 | 130.3 | 1.78 | 3.81 | 37.7 | 4.2 |
| C-LS-30hz-normal | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | normal/app | PASS | OVER | N/A | 1196.9 | 897.0 | 1196.9 | 1.57 | N/A | 8.0 | 4.8 |
| C-REF-30hz-normal | completed | reference/state-sync | 2/2 | 30/60 | 0/0/32 | normal/app | PASS | PASS | FAIL | 33.2 | 27.0 | N/A | 0.10 | N/A | 23.0 | 0.6 |
| C-RB-30hz-poor | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | poor/app | PASS | STRESS | N/A | 70.7 | 63.6 | 234.9 | 2.09 | 5.20 | 40.2 | 4.3 |
| C-LS-30hz-poor | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | poor/app | PASS | STRESS | N/A | 7245.2 | 5378.7 | 7245.2 | 1.63 | N/A | 9.1 | 3.8 |
| C-REF-30hz-poor | completed | reference/state-sync | 2/2 | 30/60 | 0/0/32 | poor/app | PASS | STRESS | FAIL | 33.6 | 27.5 | N/A | 0.10 | N/A | 23.0 | 0.6 |
| C-RB-30hz-extreme | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | extreme/app | PASS | STRESS | N/A | 135.9 | 142.6 | 415.1 | 1.61 | 6.82 | 45.7 | 4.5 |
| C-LS-30hz-extreme | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | extreme/app | PASS | STRESS | N/A | 16215.4 | 12279.9 | 16215.4 | 1.66 | N/A | 8.7 | 3.5 |
| C-REF-30hz-extreme | completed | reference/state-sync | 2/2 | 30/60 | 0/0/32 | extreme/app | PASS | STRESS | FAIL | 32.2 | 26.8 | N/A | 0.11 | N/A | 23.0 | 0.6 |
| D-RB-2p-30hz-local | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | local/none | PASS | PASS | N/A | 69.4 | 63.4 | 69.4 | 2.06 | N/A | 35.7 | 3.3 |
| D-LS-2p-30hz-local | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | local/none | PASS | PASS | N/A | 69.9 | 63.5 | 69.9 | 2.22 | N/A | 6.6 | 3.3 |
| D-RB-2p-30hz-good | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | good/app | PASS | PASS | N/A | 69.7 | 64.4 | 86.3 | 1.99 | 1.52 | 36.1 | 3.3 |
| D-LS-2p-30hz-good | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | good/app | PASS | OVER | N/A | 86.4 | 81.2 | 86.4 | 2.22 | N/A | 6.8 | 4.1 |
| D-RB-2p-30hz-normal | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | normal/app | PASS | PASS | N/A | 68.4 | 64.6 | 136.6 | 2.33 | 3.07 | 37.7 | 4.3 |
| D-LS-2p-30hz-normal | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | normal/app | PASS | OVER | N/A | 1163.7 | 899.2 | 1163.7 | 1.84 | N/A | 8.5 | 4.8 |
| D-RB-4p-30hz-local | completed | lightyear/rollback | 4/4 | 30/60 | 1/8/32 | local/none | PASS | PASS | N/A | 68.8 | 62.8 | 68.8 | 2.21 | N/A | 71.3 | 9.8 |
| D-LS-4p-30hz-local | completed | lightyear/lockstep | 4/4 | 30/60 | 1/0/32 | local/none | PASS | PASS | N/A | 68.6 | 62.6 | 68.6 | 2.02 | N/A | 13.1 | 9.8 |
| D-RB-4p-30hz-good | completed | lightyear/rollback | 4/4 | 30/60 | 1/8/32 | good/app | PASS | PASS | N/A | 71.0 | 63.9 | 86.0 | 1.86 | 1.82 | 71.6 | 9.8 |
| D-LS-4p-30hz-good | completed | lightyear/lockstep | 4/4 | 30/60 | 1/0/32 | good/app | PASS | OVER | N/A | 86.0 | 80.1 | 86.0 | 1.60 | N/A | 13.2 | 12.5 |
| D-RB-4p-30hz-normal | completed | lightyear/rollback | 4/4 | 30/60 | 1/8/32 | normal/app | PASS | PASS | N/A | 70.2 | 62.4 | 167.7 | 2.13 | 2.67 | 74.3 | 12.2 |
| D-LS-4p-30hz-normal | completed | lightyear/lockstep | 4/4 | 30/60 | 1/0/32 | normal/app | PASS | OVER | N/A | 2162.8 | 1614.2 | 2162.8 | 1.58 | N/A | 13.4 | 13.1 |
| D-RB-6p-30hz-local | completed | lightyear/rollback | 6/6 | 30/60 | 1/8/32 | local/none | PASS | PASS | N/A | 71.3 | 65.3 | 71.3 | 2.38 | N/A | 106.9 | 16.4 |
| D-LS-6p-30hz-local | completed | lightyear/lockstep | 6/6 | 30/60 | 1/0/32 | local/none | PASS | PASS | N/A | 69.9 | 65.7 | 69.9 | 2.11 | N/A | 20.6 | 16.3 |
| D-RB-6p-30hz-good | completed | lightyear/rollback | 6/6 | 30/60 | 1/8/32 | good/app | PASS | PASS | N/A | 69.7 | 63.1 | 86.8 | 1.93 | 3.02 | 107.4 | 16.3 |
| D-LS-6p-30hz-good | completed | lightyear/lockstep | 6/6 | 30/60 | 1/0/32 | good/app | PASS | OVER | N/A | 87.9 | 81.3 | 87.9 | 2.63 | N/A | 20.5 | 20.7 |
| D-RB-6p-30hz-normal | completed | lightyear/rollback | 6/6 | 30/60 | 1/8/32 | normal/app | PASS | OVER | N/A | 70.8 | 65.3 | 169.3 | 3.72 | 10.17 | 112.3 | 19.8 |
| D-LS-6p-30hz-normal | completed | lightyear/lockstep | 6/6 | 30/60 | 1/0/32 | normal/app | PASS | OVER | N/A | 2414.0 | 1813.8 | 2414.0 | 2.67 | N/A | 22.2 | 20.4 |
| E-NETEM-RB-2p-30hz-good | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | good/netem | PASS | PASS | N/A | 68.7 | 62.4 | 68.7 | 1.67 | N/A | 35.7 | 3.2 |
| E-NETEM-LS-2p-30hz-good | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | good/netem | PASS | PASS | N/A | 68.4 | 62.6 | 68.4 | 1.56 | N/A | 6.6 | 3.2 |
| E-NETEM-RB-2p-30hz-normal | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | normal/netem | PASS | PASS | N/A | 69.0 | 63.2 | 118.2 | 1.61 | 2.30 | 36.8 | 4.1 |
| E-NETEM-LS-2p-30hz-normal | completed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | normal/netem | PASS | OVER | N/A | 492.7 | 379.7 | 492.7 | 1.41 | N/A | 8.5 | 5.0 |
| E-NETEM-RB-2p-30hz-poor | failed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | poor/netem | FAIL | STRESS | N/A | N/A | N/A | N/A | N/A | N/A | N/A | N/A |
| E-NETEM-LS-2p-30hz-poor | failed | lightyear/lockstep | 2/2 | 30/60 | 1/0/32 | poor/netem | FAIL | STRESS | N/A | N/A | N/A | N/A | N/A | N/A | N/A | N/A |
| F-FPS-30-30hz | completed | lightyear/rollback | 2/2 | 30/30 | 1/8/32 | normal/app | PASS | PASS | N/A | 70.0 | 62.5 | 164.2 | 1.91 | 3.76 | 38.1 | 3.8 |
| F-FPS-60-30hz | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | normal/app | PASS | PASS | N/A | 70.4 | 62.4 | 136.4 | 1.75 | 2.46 | 37.7 | 4.3 |
| F-FPS-120-30hz | completed | lightyear/rollback | 2/2 | 30/120 | 1/8/32 | normal/app | PASS | PASS | N/A | 69.9 | 62.3 | 119.0 | 1.68 | 2.38 | 36.7 | 4.5 |
| F-UNITS-2-2p-30hz | completed | lightyear/rollback | 2/2 | 30/60 | 1/8/32 | local/none | PASS | PASS | N/A | 68.7 | 62.4 | 68.7 | 1.77 | N/A | 35.7 | 3.3 |
| F-UNITS-16-2p-30hz | completed | lightyear/rollback | 2/16 | 30/60 | 1/8/32 | local/none | PASS | PASS | N/A | 68.6 | 63.1 | 68.6 | 2.58 | N/A | 159.9 | 3.3 |
| F-UNITS-64-2p-30hz | completed | lightyear/rollback | 2/64 | 30/60 | 1/8/32 | local/none | PASS | PASS | N/A | 72.0 | 65.9 | 72.0 | 6.56 | N/A | 571.9 | 3.3 |
| F-UNITS-128-2p-30hz | completed | lightyear/rollback | 2/128 | 30/60 | 1/8/32 | local/none | PASS | OVER | N/A | 75.9 | 71.3 | 75.9 | 12.01 | N/A | 1097.4 | 3.3 |

## Сверка подтверждённых тиков Lockstep и Rollback

| Lockstep Cell | Rollback Cell | Iter | Matched/Expected | Verdict |
|---|---|---:|---:|---|
| A-PAIR-2p-30hz-d1-w4[lockstep] | A-PAIR-2p-30hz-d1-w4[rollback] | 1 | 150/150 | PASS |
| A-PAIR-2p-30hz-d1-w4[lockstep] | A-PAIR-2p-30hz-d1-w4[rollback] | 2 | 150/150 | PASS |
| A-PAIR-2p-30hz-d1-w4[lockstep] | A-PAIR-2p-30hz-d1-w4[rollback] | 3 | 150/150 | PASS |
| A-PAIR-2p-30hz-d1-w4[lockstep] | A-PAIR-2p-30hz-d1-w4[rollback] | 4 | 150/150 | PASS |
| A-PAIR-2p-30hz-d1-w4[lockstep] | A-PAIR-2p-30hz-d1-w4[rollback] | 5 | 150/150 | PASS |
| B-LS-15hz-d1-w0-h32 | B-RB-15hz-d1-w4-h32 | 1 | 75/75 | PASS |
| B-LS-30hz-d1-w0-h32 | B-RB-30hz-d1-w4-h32 | 1 | 150/150 | PASS |
| B-LS-60hz-d1-w0-h32 | B-RB-60hz-d1-w4-h32 | 1 | 300/300 | PASS |
| B-LS-30hz-d0-w0-h32 | B-RB-30hz-d0-w4-h32 | 1 | 150/150 | PASS |
| B-LS-30hz-d2-w0-h32 | B-RB-30hz-d2-w4-h32 | 1 | 150/150 | PASS |
| B-LS-30hz-d1-w0-h32 | B-RB-30hz-d1-w8-h32 | 1 | 150/150 | PASS |
| B-LS-30hz-d1-w0-h32 | B-RB-30hz-d1-w4-h16 | 1 | 150/150 | PASS |
| C-LS-30hz-local | C-RB-30hz-local | 1 | 150/150 | PASS |
| C-LS-30hz-good | C-RB-30hz-good | 1 | 150/150 | PASS |
| C-LS-30hz-normal | C-RB-30hz-normal | 1 | 150/150 | PASS |
| C-LS-30hz-poor | C-RB-30hz-poor | 1 | 150/150 | PASS |
| C-LS-30hz-extreme | C-RB-30hz-extreme | 1 | 150/150 | PASS |
| D-LS-2p-30hz-local | D-RB-2p-30hz-local | 1 | 150/150 | PASS |
| D-LS-2p-30hz-good | D-RB-2p-30hz-good | 1 | 150/150 | PASS |
| D-LS-2p-30hz-normal | D-RB-2p-30hz-normal | 1 | 150/150 | PASS |
| D-LS-4p-30hz-local | D-RB-4p-30hz-local | 1 | 150/150 | PASS |
| D-LS-4p-30hz-good | D-RB-4p-30hz-good | 1 | 150/150 | PASS |
| D-LS-4p-30hz-normal | D-RB-4p-30hz-normal | 1 | 150/150 | PASS |
| D-LS-6p-30hz-local | D-RB-6p-30hz-local | 1 | 150/150 | PASS |
| D-LS-6p-30hz-good | D-RB-6p-30hz-good | 1 | 150/150 | PASS |
| D-LS-6p-30hz-normal | D-RB-6p-30hz-normal | 1 | 150/150 | PASS |
| E-NETEM-LS-2p-30hz-good | E-NETEM-RB-2p-30hz-good | 1 | 150/150 | PASS |
| E-NETEM-LS-2p-30hz-normal | E-NETEM-RB-2p-30hz-normal | 1 | 150/150 | PASS |
| E-NETEM-LS-2p-30hz-poor | E-NETEM-RB-2p-30hz-poor | 1 | 0/150 | FAIL |
| A-PAIR-2p-30hz-d1-w4[lockstep] | F-FPS-30-30hz | 1 | 150/150 | PASS |
| A-PAIR-2p-30hz-d1-w4[lockstep] | F-FPS-60-30hz | 1 | 150/150 | PASS |
| A-PAIR-2p-30hz-d1-w4[lockstep] | F-FPS-120-30hz | 1 | 150/150 | PASS |
| A-PAIR-2p-30hz-d1-w4[lockstep] | F-UNITS-2-2p-30hz | 1 | 150/150 | PASS |

## Дополнительная проверка задержки ввода

После основной матрицы выполнили по три запуска с шестью пирами, seed 12345…12347 и одной последовательностью действий. В каждом варианте все три комнаты завершили по 150 тиков. В каждой комнате все шесть пиров получили по 36 итоговых событий приказов с ожидаемыми исполнителями и тиками. Значения в таблице — наибольший p95 по пирам и повторам. Поправка XZ — максимальное смещение сущности между предварительной и пересчитанной версией снимка в момент отката.

| Задержка, тики | Прямое, мс | RTS, мс | Подтверждение, мс | Поправка XZ, м | Лаг подтверждений, тики | Восстановление, мс | Весь пересчёт за кадр, мс |
|---|---:|---:|---:|---:|---:|---:|---:|
| 0 | 37,88 | 33,57 | 170,41 | 0,56 | 3 | 2,307 | 6,668 |
| 1 | 71,66 | 65,31 | 153,29 | 0,28 | 2 | 0,425 | 5,612 |

Оба дополнительных набора прошли бюджеты. Превышение в основной серии D-RB-6p-30hz-normal остаётся в итоговой оценке. Повторение после сборки стенда из [справочника](cli.md) выполняется из корня репозитория.

```bash
for delay in 0 1; do
  node scripts/bench-network.mjs --provider lightyear --sync rollback \
    --peers 6 --hz 30 --fps 60 --delay "$delay" --window 8 --history 32 \
    --profile normal --seed 12345 --repeat 3
done
```
