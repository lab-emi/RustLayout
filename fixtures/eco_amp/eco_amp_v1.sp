* ECO fixture v1
* SPDX-License-Identifier: Apache-2.0
* SPDX-FileCopyrightText: 2026 RustEDA contributors
* Five-transistor OTA with a resistor bias (IHP SG13G2), the base of the `sdl sync` ECO tests.
.subckt eco_amp inp inn out vdd vss
M1 n1 inp tail vss sg13_lv_nmos w=10u l=0.5u ng=2
M2 out inn tail vss sg13_lv_nmos w=10u l=0.5u ng=2
M3 n1 n1 vdd vdd sg13_lv_pmos w=4u l=0.5u ng=2
M4 out n1 vdd vdd sg13_lv_pmos w=4u l=0.5u ng=2
M5 tail bias vss vss sg13_lv_nmos w=4u l=1u ng=2
R1 vdd bias 20k
.ends eco_amp
