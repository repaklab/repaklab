"""Make films.tsv and shared.tsv (the app's film list) from The Big Film Database.

    python -I make_films.py <film_database.csv>

Source: github.com/dxdatabase/Open-source-film-database, film_database.csv, CC BY-SA 4.0; see
NOTICE.md. The input is untrusted data: it is only read as text. The output is written beside
this script and depends only on the CSV and overrides.tsv, so running it again changes nothing.

How a database row becomes a film:
 1. only rows with a code a film edge can carry (DX extract = product * 16 + generation, 16-2047);
 2. rows the database itself calls uncertain are left out (overrides.tsv can keep one), as are
    nameless cans when the code has a named film;
 3. the name is cleaned (search tags, emulsion codes, box notes), the brand taken from its first
    words, the model and type from FAMILIES, else from words that say the type outright;
 4. overrides.tsv corrects single rows;
 5. rows with the same code, brand, type, model and ISO become one film, "current" if any of
    them is still sold;
 6. the well-known 35 mm films without a code that overrides.tsv names (nocode) go at the end.
The type is "?" when nothing says it. shared.tsv names the codes that several films share.
"""

import csv
import io
import os
import re
import sys
from collections import defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
SPEEDS = "25|32|40|50|64|80|100|125|160|200|250|320|400|500|640|800|1000|1600|3200"

# Brand by the start of the name: (pattern, brand). The first match wins; no match: first word.
BRANDS = [
    (r"agfaphoto\b", "AgfaPhoto"),
    (r"agfa\b", "Agfa"),
    (r"(fujifilm|fuji|fujicolor|fujichrome)\b", "Fujifilm"),
    (r"kodak(-path[eé])?\b", "Kodak"),
    (r"konica( minolta)?\b", "Konica"),
    (r"sakuracolor\b", "Konica"),
    (r"(3m )?scotch ?(?=color|chrome|\b)", "3M Scotch"),
    (r"imation\b", "Imation"),
    (r"ferrania( [il]maging)?\b", "Ferrania"),
    (r"foma\b", "Foma"),
    (r"ilford\b", "Ilford"),
    (r"kentmere\b", "Kentmere"),
    (r"harman\b", "Harman"),
    (r"lucky( color)?\b", "Lucky"),
    (r"orwo\b", "ORWO"),
    (r"(kono! )?(dustin adams photo )?dubble(film)?\b", "Dubblefilm"),
    (r"kono!", "Kono!"),
    (r"maco( macophot)?\b", "Maco"),
    (r"arista\b", "Arista"),
    (r"alfo\b", "Alfo"),
    (r"albert heijn\b", "Albert Heijn"),
    (r"bi lo\b", "BI-LO"),
    (r"black & gold\b", "Black & Gold"),
    (r"black's\b", "Black's"),
    (r"bonusprint\b", "Bonusprint"),
    (r"cannon power|canopower", "Canopower"),
    (r"chlecker|schlecker", "Schlecker"),
    (r"clear color\b", "Clear Color"),
    (r"club color\b", "Club Color"),
    (r"coles reliance\b", "Coles Reliance"),
    (r"color plus\b", "Color Plus"),
    (r"dale laboratories\b", "Dale Laboratories"),
    (r"dm paradies\b", "DM Paradies"),
    (r"efiniti uxi\b", "Efiniti Uxi"),
    (r"era color\b", "Era"),
    (r"euro print\b", "Euro Print"),
    (r"f8 photo\b", "F8 Photo"),
    (r"family dollar\b", "Family Dollar"),
    (r"foto king\b", "Foto King"),
    (r"fotolabo club\b", "Fotolabo Club"),
    (r"fotos film\b", "Fotos"),
    (r"france loisirs\b", "France Loisirs"),
    (r"happy color\b", "Happy Color"),
    (r"infa infacolor\b", "Infa"),
    (r"isokta\b", "Isokta"),
    (r"kirkland( signature)?\b", "Kirkland"),
    (r"klick max\b", "Klick"),
    (r"life brand\b", "Life Brand"),
    (r"likon film\b", "Likon"),
    (r"little tikes\b", "Little Tikes"),
    (r"market basket\b", "Market Basket"),
    (r"max spielmann\b", "Max Spielmann"),
    (r"mirage films\b", "Mirage"),
    (r"my heart\b", "My Heart"),
    (r"müller photo\b", "Müller"),
    (r"nation photo\b", "Nation Photo"),
    (r"no frills\b\.?", "No Frills"),
    (r"o\.k\.", "O.K."),
    (r"one film\b", "Polaroid"),
    (r"pc president's choice( / le choix du président)?", "President's Choice"),
    (r"pc color\b", "PC Color"),
    (r"photo hall\b", "Photo Hall"),
    (r"photo service\b", "Photo Service"),
    (r"porst\b", "Porst"),
    (r"power geek\b", "Power Geek"),
    (r"press color\b", "Press Color"),
    (r"presto print\b", "Presto Print"),
    (r"profi color\b", "Profi Color"),
    (r"rite aid\b", "Rite Aid"),
    (r"ritz\b", "Ritz"),
    (r"sakura international\b", "Sakura International"),
    (r"samsung\b", "Samsung"),
    (r"seattle photoworks\b", "Seattle PhotoWorks"),
    (r"snap sights\b", "Snap Sights"),
    (r"soul color\b", "Soul Color"),
    (r"sooter's\b", "Sooter's"),
    (r"spectra colour\b", "Spectra"),
    (r"system 800\b", "System"),
    (r"tudor( tudorcolor| color)?\b|tudorcolor\b", "Tudor"),
    (r"western family\b", "Western Family"),
    (r"xiamen fuda\b", "Fuda"),
    (r"yes!star\b", "Yes!Star"),
    (r"york\b", "York"),
    (r"catlabs\b", "CatLABS"),
    (r"asda\b", "ASDA"),
    (r"cvs\b", "CVS"),
    (r"fnac\b", "Fnac"),
    (r"hema\b", "Hema"),
    (r"nika( nikacolor)?\b", "NikaColor"),
    (r"motophoto\b", "MotoPhoto"),
    (r"expert\b", "Expert"),
    (r"ificolor\b", "Ificolor"),
    (r"safeway\b", "Safeway"),
    (r"raks( rakscolor)?\b", "Raks"),
    (r"hp\b", "HP"),
    (r"kalt\b", "Kalt"),
    (r"acme\b", "ACME"),
]

# Cans without a name of their own.
NAMELESS = re.compile(
    r"^(unknown|generic|white (can|label|paper|/)|whitelabel|black (can|& white can)|blue (unknown|and white)|no name"
    r"|colou?r (print|negative)|film \(|film$|germany film inside|italian film inside|colour print film)",
    re.I,
)

N, B, S, U = "n", "b", "s", "?"

# Model and type by brand: (brand, pattern in the cleaned lower-case name, type, model). In a
# model, {iso} is the film's speed and {1}, {2} are the pattern's groups (upper case). The first
# match wins, so the narrower names come first.
FAMILIES = [
    # Kodak, black and white
    ("Kodak", r"t-?max.*3200|p3200", B, "T-Max P3200"),
    ("Kodak", r"t400cn", B, "T400CN"),
    ("Kodak", r"t-?max.*?(100|400)", B, "T-Max {1}"),
    ("Kodak", r"tri-?x", B, "Tri-X 400"),
    ("Kodak", r"plus-x", B, "Plus-X 125"),
    ("Kodak", r"panatomic", B, "Panatomic-X 32"),
    ("Kodak", r"bw400cn", B, "BW400CN"),
    ("Kodak", r"black ?(&|and) ?white", B, "Black & White 400 (C-41)"),
    ("Kodak", r"technical pan", B, "Technical Pan"),
    ("Kodak", r"high speed (ir|infrared)", B, "High Speed Infrared HIE"),
    ("Kodak", r"cosmos", B, "Cosmos 400"),
    ("Kodak", r"academy", B, "Academy 200"),
    ("Kodak", r"rapid process copy", B, "Rapid Process Copy"),
    ("Kodak", r"recording film 2475", B, "Recording Film 2475"),
    ("Kodak", r"ektagraphic", B, "Ektagraphic HC Slide"),
    ("Kodak", r"commercial", U, "Commercial 200"),
    # Kodak, slide
    ("Kodak", r"splicer", S, "Kodachrome Splicer Test"),
    ("Kodak", r"kodachrome (\d+) professional|kodachrome 64 film pkr", S, "Kodachrome {iso} Professional"),
    ("Kodak", r"kodachrome (\d+)", S, "Kodachrome {1}"),
    ("Kodak", r"extra ?color", S, "Elite Chrome Extra Color 100"),
    ("Kodak", r"elite ?chrome (\d+)", S, "Elite Chrome {1}"),
    ("Kodak", r"ektachrome.*infrared", S, "Ektachrome Infrared"),
    ("Kodak", r"ektachrome.*(e(?:100|200)(?:vs|gx|gp|g|s)?)\b", S, "Ektachrome {1}"),
    ("Kodak", r"ektachrome elite ii (\d+)", S, "Ektachrome Elite II {1}"),
    ("Kodak", r"ektachrome elite (\d+)", S, "Ektachrome Elite {1}"),
    ("Kodak", r"ektachrome lumiere (\d+x?)", S, "Ektachrome Lumiere {1}"),
    ("Kodak", r"ektachrome panther (\d+x?)", S, "Ektachrome Panther {1}"),
    ("Kodak", r"ektachrome select (\d+x?)", S, "Ektachrome Select {1}"),
    ("Kodak", r"ektachrome dyna (ex\d+)", S, "Ektachrome Dyna {1}"),
    ("Kodak", r"ektachrome.*duplicating", S, "Ektachrome Duplicating"),
    ("Kodak", r"ektachrome underwater", S, "Ektachrome Underwater"),
    ("Kodak", r"ektachrome p800/1600", S, "Ektachrome P800/1600"),
    ("Kodak", r"ektachrome (p1600)", S, "Ektachrome {1}"),
    ("Kodak", r"ektachrome (\d+) ?hc", S, "Ektachrome {1}HC"),
    ("Kodak", r"ektachrome (\d+) plus", S, "Ektachrome {1} Plus"),
    ("Kodak", r"ektachrome (\d+[tx])", S, "Ektachrome {1}"),
    ("Kodak", r"ektachrome (\d+) prof", S, "Ektachrome {1} Professional"),
    ("Kodak", r"ektachrome (\d+)", S, "Ektachrome {1}"),
    # Kodak, colour negative
    ("Kodak", r"portra (\d+) ?(nc|vc|uc|t)\b", N, "Portra {1}{2}"),
    ("Kodak", r"portra (\d+)", N, "Portra {1}"),
    ("Kodak", r"(?:ultra|elite) color (\d+uc)", N, "Ultra Color {1}"),
    ("Kodak", r"ultra ?max", N, "UltraMax 400"),
    ("Kodak", r"multispeed", N, "Ektapress Multispeed"),
    ("Kodak", r"ektapress (gold ii|gold|plus) (\d+)", N, "Ektapress {t1} {2}"),
    ("Kodak", r"ektapress pj ?(\d+)", N, "Ektapress PJ{1}"),
    ("Kodak", r"ektacolor pro gold", N, "Ektacolor Pro Gold {iso}"),
    ("Kodak", r"ektacolor gold ii", N, "Ektacolor Gold II {iso}"),
    ("Kodak", r"ektacolor gold", N, "Ektacolor Gold {iso}"),
    ("Kodak", r"ektacolor bp", N, "Ektacolor BP 160"),
    ("Kodak", r"ektar 25 prof", N, "Ektar 25 Professional"),
    ("Kodak", r"ektar (\d+)", N, "Ektar {1}"),
    ("Kodak", r"royal gold (\d+)", N, "Royal Gold {1}"),
    ("Kodak", r"super gold (\d+)", N, "Super Gold {1}"),
    ("Kodak", r"royal supra (\d+)", N, "Royal Supra {1}"),
    ("Kodak", r"supra (\d+)", N, "Supra {1}"),
    ("Kodak", r"ultima", N, "Ultima 100"),
    ("Kodak", r"kodacolor vr-g ?(\d+)", N, "Kodacolor VR-G {1}"),
    ("Kodak", r"kodacolor vr ?(\d+).* plus|kodacolor vr ?(\d+) plus", N, "Kodacolor VR Plus {iso}"),
    ("Kodak", r"kodacolor vr ?(\d+)", N, "Kodacolor VR {1}"),
    ("Kodak", r"kodacolor gold", N, "Kodacolor Gold {iso}"),
    ("Kodak", r"kodacolor print", N, "Kodacolor Print {iso}"),
    ("Kodak", r"kodacolor", N, "Kodacolor {iso}"),
    ("Kodak", r"gold ultra zoom", N, "Gold Ultra Zoom 800"),
    ("Kodak", r"gold ultra", N, "Gold Ultra {iso}"),
    ("Kodak", r"gold max", N, "Gold Max {iso}"),
    ("Kodak", r"gold plus", N, "Gold Plus {iso}"),
    ("Kodak", r"gold super", N, "Gold Super {iso}"),
    ("Kodak", r"gold (iii|ii)\b", N, "Gold {1} {iso}"),
    ("Kodak", r"gold", N, "Gold {iso}"),
    ("Kodak", r"farbwelt", N, "Farbwelt {iso}"),
    ("Kodak", r"funtime", N, "Funtime {iso}"),
    ("Kodak", r"retina", N, "Retina 100"),
    ("Kodak", r"autocolor", N, "Autocolor 100"),
    ("Kodak", r"color ?plus", N, "ColorPlus 200"),
    ("Kodak", r"max zoom", N, "Max Zoom 800"),
    ("Kodak", r"max (\d+)", N, "Max {1}"),
    ("Kodak", r"plus digital", N, "Plus Digital {iso}"),
    ("Kodak", r"high definition", N, "High Definition {iso}"),
    ("Kodak", r"profoto xl", N, "ProFoto XL 100"),
    ("Kodak", r"profoto", N, "ProFoto 100"),
    ("Kodak", r"proimage", N, "Pro Image 100"),
    ("Kodak", r"pro 400 mc", N, "Pro 400 MC"),
    ("Kodak", r"pro (\d+)", N, "Pro {1}"),
    ("Kodak", r"color negative ii|color negative type s", N, "Professional Color Negative Type S"),
    ("Kodak", r"colou?r negative", N, "Color Negative {iso}"),
    ("Kodak", r"vericolor iii", N, "Vericolor III 160"),
    ("Kodak", r"vericolor 400", N, "Vericolor 400"),
    ("Kodak", r"ultra 400", N, "Ultra 400"),
    ("Kodak", r"^\d+ .*single use cameras|^\d+ white can|^\d+ gc|^\d+ 35mm", N, "{iso} (single-use camera)"),
    ("Kodak", r"^iso (\d+)", N, "{1}"),
    # Fujifilm
    ("Fujifilm", r"neopan 400cn", B, "Neopan 400CN"),
    ("Fujifilm", r"velvia 100f", S, "Velvia 100F"),
    ("Fujifilm", r"velvia 100", S, "Velvia 100"),
    ("Fujifilm", r"velvia", S, "Velvia 50"),
    ("Fujifilm", r"fortia sp", S, "Fortia SP 50"),
    ("Fujifilm", r"fortia", S, "Fortia 50"),
    ("Fujifilm", r"(provia|astia) (\d+[fx]?)", S, "{t1} {2}"),
    ("Fujifilm", r"sensia ii (\d+)", S, "Sensia II {1}"),
    ("Fujifilm", r"sensia (\d+)", S, "Sensia {1}"),
    ("Fujifilm", r"trebi 100c", S, "Trebi 100C"),
    ("Fujifilm", r"t64 prof", S, "T64 Professional"),
    ("Fujifilm", r"64t", S, "64T Type II"),
    ("Fujifilm", r"duplicating", S, "Fujichrome Duplicating CDU"),
    ("Fujifilm", r"digital output", S, "Fujichrome Digital Output"),
    ("Fujifilm", r"ms 100-1000", S, "Fujichrome MS 100/1000"),
    ("Fujifilm", r"fujichrome (100d|100rd|400rh)", S, "Fujichrome {1}"),
    ("Fujifilm", r"fujichrome (1600|rh1600|rsp)", S, "Fujichrome 1600"),
    ("Fujifilm", r"pro (160ns|160nc|160s|160c|400h|800z)", N, "Pro {1}"),
    ("Fujifilm", r"pro 400", N, "Pro 400"),
    ("Fujifilm", r"160s prof", N, "Fujicolor 160S"),
    ("Fujifilm", r"160ns", N, "Fujicolor 160NS"),
    ("Fujifilm", r"(nps|npc|nph|npz) (\d+)", N, "{1} {2}"),
    ("Fujifilm", r"hg 400 prof", N, "NHG 400"),
    ("Fujifilm", r"reala ace", N, "Reala Ace 100"),
    ("Fujifilm", r"reala", N, "Reala 100"),
    ("Fujifilm", r"press (\d+)", N, "Press {1}"),
    ("Fujifilm", r"superia venus (\d+)", N, "Superia Venus {1}"),
    ("Fujifilm", r"superia x-tra (\d+)", N, "Superia X-Tra {1}"),
    ("Fujifilm", r"superia premium (\d+)", N, "Superia Premium {1}"),
    ("Fujifilm", r"superia (\d+)", N, "Superia {1}"),
    ("Fujifilm", r"natura", N, "Natura 1600"),
    ("Fujifilm", r"true definition", N, "True Definition 400"),
    ("Fujifilm", r"super (hrii|hr|hqii|hq|hgii|hgv|hg) ?(\d+)", N, "Super {fj1} {2}"),
    ("Fujifilm", r"super g plus (\d+)", N, "Super G Plus {1}"),
    ("Fujifilm", r"super g ace (\d+)", N, "Super G Ace {1}"),
    ("Fujifilm", r"super g (\d+)", N, "Super G {1}"),
    ("Fujifilm", r"super v ?100", N, "Super V 100"),
    ("Fujifilm", r"super (\d+)", N, "Super {1}"),
    ("Fujifilm", r"f-ii 400", N, "Fujicolor F-II 400"),
    ("Fujifilm", r"hr ?(\d+)", N, "Fujicolor HR {1}"),
    ("Fujifilm", r"proplus( ii)? (\d+)", N, "Fujicolor ProPlus{1} {2}"),
    ("Fujifilm", r"provalue", N, "ProValue 200"),
    ("Fujifilm", r"ykl", N, "YKL 100"),
    ("Fujifilm", r"panorama", N, "Panorama 400 (single-use camera)"),
    ("Fujifilm", r"quicksnap", N, "QuickSnap {iso} (single-use camera)"),
    ("Fujifilm", r"industrial", N, "Fujicolor Industrial {iso}"),
    ("Fujifilm", r"fujicolor c(100|200)", N, "Fujicolor C{1}"),
    ("Fujifilm", r"fujicolor (?:s|z)?(\d+)", N, "Fujicolor {1}"),
    ("Fujifilm", r"200 made in usa", N, "200 (made in USA)"),
    ("Fujifilm", r"(\d+) china", N, "{1} (made in China)"),
    # Agfa
    ("Agfa", r"apx (\d+)", B, "APX {1}"),
    ("Agfa", r"ortho 25", B, "Ortho 25 Professional"),
    ("Agfa", r"scala", B, "Scala 200 (B&W slide)"),
    ("Agfa", r"rsx ii (\d+)", S, "RSX II {1}"),
    ("Agfa", r"rsx ?(\d+)", S, "RSX {1}"),
    ("Agfa", r"\brs (\d+)( plus)?", S, "Agfachrome RS {1}{t2}"),
    ("Agfa", r"ct precisa (\d+)", S, "CT Precisa {1}"),
    ("Agfa", r"ctx ?(\d+)", S, "Agfachrome CTx {1}"),
    ("Agfa", r"ct ?100i", S, "Agfachrome CT 100i"),
    ("Agfa", r"ct ?(\d+)", S, "Agfachrome CT {1}"),
    ("Agfa", r"vista (\d+)", N, "Vista {1}"),
    ("Agfa", r"hdc ?(\d+)( plus)?", N, "Agfacolor HDC {1}{t2}"),
    ("Agfa", r"xrs ?(\d+)(lc)?", N, "Agfacolor XRS {1}{2}"),
    ("Agfa", r"xrg ?(\d+)", N, "Agfacolor XRG {1}"),
    ("Agfa", r"xrc ?(\d+)", N, "Agfacolor XRC {1}"),
    ("Agfa", r"xr ?100i", N, "Agfacolor XR 100i"),
    ("Agfa", r"xr ?(\d+)", N, "Agfacolor XR {1}"),
    ("Agfa", r"xps ?160", N, "Portrait XPS 160"),
    ("Agfa", r"portrait 160", N, "Portrait 160"),
    ("Agfa", r"optima prestige (\d+)", N, "Optima Prestige {1}"),
    ("Agfa", r"optima ii (\d+)", N, "Optima II {1}"),
    ("Agfa", r"optima (\d+)", N, "Optima {1}"),
    ("Agfa", r"ultra (\d+)", N, "Ultra {1}"),
    ("Agfa", r"futura ii (\d+)", N, "Futura II {1} (APS)"),
    ("Agfa", r"futura (\d+)", N, "Futura {1} (APS)"),
    ("Agfa", r"star (\d+)", N, "Star {1} (APS)"),
    ("Agfa", r"agfacolor (\d+)", N, "Agfacolor {1}"),
    ("AgfaPhoto", r"apx (\d+)", B, "APX {1}"),
    ("AgfaPhoto", r"ct precisa", S, "CT Precisa 100"),
    ("AgfaPhoto", r"vista plus (\d+)", N, "Vista Plus {1}"),
    ("AgfaPhoto", r"vista (\d+)", N, "Vista {1}"),
    # Konica
    ("Konica", r"monochrome", B, "Monochrome VX 400 (C-41)"),
    ("Konica", r"chrome sinbi (\d+)", S, "Sinbi {1}"),
    ("Konica", r"chrome sinra", S, "Sinra 100"),
    ("Konica", r"chrome centuria", S, "Chrome Centuria 100"),
    ("Konica", r"chrome r-(\d+)", S, "Chrome R-{1}"),
    ("Konica", r"chrome mc100", S, "Chrome MC100"),
    ("Konica", r"sakuracolor r-100", S, "Sakurachrome R-100"),
    ("Konica", r"sakuracolor sr-100", N, "Sakuracolor SR-100"),
    ("Konica", r"centuria super (\d+)", N, "Centuria Super {1}"),
    ("Konica", r"centuria portrait", N, "Centuria Portrait 400"),
    ("Konica", r"centuria dnp (\d+)", N, "Centuria DNP {1}"),
    ("Konica", r"centuria business.*?(\d+)", N, "Centuria {1}"),
    ("Konica", r"centuria (\d+)", N, "Centuria {1}"),
    ("Konica", r"business.*ct(\d+)", N, "Business CT{1}N"),
    ("Konica", r"film>in.*?(\d+)", N, "Film-in {1} (single-use camera)"),
    ("Konica", r"color super sr-(\d+)", N, "Super SR {1}"),
    ("Konica", r"super (dd|xg) (\d+)", N, "Super {1} {2}"),
    ("Konica", r"(srg|sr-g|sr-v) (\d+)", N, "{1} {2}"),
    ("Konica", r"sr (\d+)", N, "SR {1}"),
    ("Konica", r"(vx|lv|jx|xg|sxg|gx) ?(\d+)(m\b|-m\b)?(?: super)?", N, "{1} {2}{3}"),
    ("Konica", r"gxii ?100", N, "GX II 100"),
    ("Konica", r"impresa (\d+)", N, "Impresa {1}"),
    ("Konica", r"baby film", N, "Baby Film 200"),
    ("Konica", r"professional 160", N, "Professional 160"),
    ("Konica", r"print film 100", N, "Print Film 100"),
    # Scotch / Imation / Ferrania
    ("3M Scotch", r"^chrome 800/3200", S, "Chrome 800/3200"),
    ("3M Scotch", r"^chrome (\d+)", S, "Chrome {1}"),
    ("3M Scotch", r"exl ?(\d+)( plus)?", N, "Color EXL {1}{t2}"),
    ("3M Scotch", r"exh ?(\d+)", N, "Color EXH {1}"),
    ("3M Scotch", r"(\d+) (atg\d)", N, "Color {1} {2}"),
    ("3M Scotch", r"at ?(\d+)|(\d+)at", N, "Color AT {iso}"),
    ("3M Scotch", r"hr", N, "Color HR {iso}"),
    ("Imation", r"chrome (\d+t?)", S, "Chrome {1}"),
    ("Imation", r"color hp ?(\d+)", N, "Color HP {1}"),
    ("Ferrania", r"solaris chrome", S, "Solaris Chrome 100"),
    ("Ferrania", r"fg plus (\d+)", N, "Solaris FG Plus {1}"),
    ("Ferrania", r"fg ?(\d+)i", N, "Solaris FG {1}i"),
    ("Ferrania", r"fg ?(\d+)", N, "Solaris FG {1}"),
    # Foma, Ilford, Kentmere, Harman, Orwo, Lucky
    ("Foma", r"fomapan (\d+)", B, "Fomapan {1}"),
    ("Foma", r"equicolor", N, "Equicolor Premium 400"),
    ("Ilford", r"ilfocolor|colors 100", N, "Ilfocolor {iso}"),
    ("Ilford", r"hp5.*plus", B, "HP5 Plus"),
    ("Ilford", r"hp5", B, "HP5"),
    ("Ilford", r"fp4.*plus", B, "FP4 Plus"),
    ("Ilford", r"fp4", B, "FP4"),
    ("Ilford", r"pan f.*plus", B, "Pan F Plus"),
    ("Ilford", r"pan f", B, "Pan F"),
    ("Ilford", r"pan (\d+)", B, "Pan {1}"),
    ("Ilford", r"xp2 super", B, "XP2 Super"),
    ("Ilford", r"(xp\d)", B, "{1} 400"),
    ("Ilford", r"delta (\d+)|400 delta", B, "Delta {iso}"),
    ("Ilford", r"sfx ?200", B, "SFX 200"),
    ("Ilford", r"ortho plus", B, "Ortho Plus"),
    ("Ilford", r"(sp81\dt)", B, "{1} (surveillance)"),
    ("Ilford", r"(h125|h400)", B, "{1}"),
    ("Ilford", r"(a|universal|black) (\d+)", B, "{t1} {2}"),
    ("Kentmere", r"(\d+)", B, "{1}"),
    ("Harman", r"phoenix ii", N, "Phoenix II 200"),
    ("Harman", r"phoenix", N, "Phoenix 200"),
    ("Harman", r"red", N, "Red 125"),
    ("Harman", r"switch azure", N, "Switch Azure 125"),
    ("ORWO", r"orwopan (\d+)", B, "Orwopan {1}"),
    ("ORWO", r"orwochrome", S, "Orwochrome RC100"),
    ("ORWO", r"(cng-|qrs-|cns|cnn|ocn)(\d+)", N, "{1}{2}"),
    ("Lucky", r"shd ?(\d+) new", B, "SHD {1} New"),
    ("Lucky", r"shd ?(\d+) cn", B, "SHD {1} CN (C-41)"),
    ("Lucky", r"shd ?(\d+)", B, "SHD {1}"),
    ("Lucky", r"luckychrome", S, "Luckychrome 100"),
    ("Lucky", r"(super )?gbr plus (\d+)", N, "{t1} GBR Plus {2}"),
    ("Lucky", r"super (\d+) new", N, "Super {1} New"),
    ("Lucky", r"super (\d+)", N, "Super {1}"),
    ("Lucky", r"^(\d+\+?)", N, "Color {1}"),
    ("Lucky", r"color", N, "Color {iso}"),
    # Brands sold as such, made by others
    ("Lomography", r"earl grey", B, "Earl Grey 100"),
    ("Lomography", r"lady grey", B, "Lady Grey 400"),
    ("Lomography", r"silver tone", B, "Silvertone 100"),
    ("Lomography", r"xpro chrome", S, "X-Pro Chrome 100"),
    ("Lomography", r"tungsten 64", S, "X Tungsten 64"),
    ("Lomography", r"redscale", N, "Redscale XR 100"),
    ("Lomography", r"fine color", N, "Fine Color 100"),
    ("Lomography", r"f²", N, "Color Negative F²/400"),
    ("Lomography", r"color (negative|print film)", N, "Color Negative {iso}"),
    ("Perutz", r"chrome", S, "Chrome CR 100"),
    ("Perutz", r"primera (\d+)", N, "Primera {1}"),
    ("Perutz", r"pr ?100", N, "PR 100"),
    ("Perutz", r"sc ?(\d+)", N, "SC {1}"),
    ("Perutz", r"200 color", N, "Color 200"),
    ("Rollei", r"r³", B, "R3"),
    ("Rollei", r"retro (\d+s?)", B, "Retro {1}"),
    ("Rollei", r"infrared", B, "Infrared 400"),
    ("Rollei", r"crossbird", S, "Crossbird 200"),
    ("Rollei", r"cn200", N, "Digibase CN200 Pro"),
    ("Rollei", r"cr200", S, "Digibase CR200 Pro"),
    ("Polaroid", r"high ?definition.*?(\d00)", N, "High Definition {1}"),
    ("Polaroid", r"one film (\d+)", N, "One Film {1}"),
    ("Polaroid", r"hdf-?1", N, "HDF1"),
    ("Polaroid", r"(\d+) plus", N, "{1} Plus"),
    ("Polaroid", r"(cp)(\d+)", N, "{1}{2}"),
    ("Voigtländer", r"chrome", S, "V Chrome 100"),
    ("Voigtländer", r"v200", N, "V200"),
    ("Porst", r"chromex", S, "ChromeX 100"),
    ("Porst", r"color", N, "Color {iso}"),
    ("My Heart", r"sweetheart", N, "Sweetheart 200"),
    ("Life Brand", r"lifecolor", N, "LifeColor 100"),
    ("Era", r"er100", N, "Color ER100"),
    ("Dubblefilm", r"(\w+)", N, "{t1}"),
    ("Kono!", r"ufo", N, "UFO"),
    ("Kono!", r"(?:original )?(\w+)", N, "{t1}"),
    ("Efke", r"kb(\d+)", B, "KB{1}"),
    ("Bergger", r"pancro", B, "Pancro 400"),
    ("Arista", r"edu ultra (\d+)", B, "EDU Ultra {1}"),
    ("Arista", r"premium (\d+)", B, "Premium {1}"),
]

# Speeds the names leave out (None: the name's number is a range).
KNOWN_ISO = {
    ("Ilford", "HP5"): 400, ("Ilford", "HP5 Plus"): 400, ("Ilford", "FP4"): 125, ("Ilford", "FP4 Plus"): 125,
    ("Ilford", "Pan F"): 50, ("Ilford", "Pan F Plus"): 50,
    ("3M Scotch", "Chrome 800/3200"): None, ("Kodak", "Ektachrome P800/1600"): None, ("Fujifilm", "Fujichrome MS 100/1000"): None,
}  # fmt: skip
# Dubblefilm and Kono! are Kodak ColorPlus 200, exposed beforehand.
BRAND_ISO = {"Dubblefilm": 200, "Kono!": 200}

SLIDE = re.compile(r"slides?\b|chrome|diafilm|\bdia\b|farbdiapositive|velvia|provia|precisa", re.I)
BW = re.compile(r"b&w|black ?(&|and|-and-) ?white|zwart-wit|monochrom|fomapan|kentmere|t-?max|tri-?x|plus-x|\bapx\b|efke|ilford delta", re.I)
NEG = re.compile(
    r"colou?r|couleur|kleuren|farbbilder|farbwelt|fujifilm|\bc-?41\b|superia|x-?tra\b|vista|solaris|centuria|perutz"
    r"|kodak (gold|negative)|imation hp|\bfuji (c?[1248]00|super)|konica (super )?(vx|sr|xg)|\bxrg\b|colou?r ?negative|cn-16",
    re.I,
)

# Words that say nothing about which film it is, for brands without FAMILIES entries.
FILLER = re.compile(
    r"\b(film for (true )?colou?r (negative )?prints?|for (true )?colou?r prints?|colou?r print(s)? films?|colou?r films? prints?|colou?r negative films?"
    r"|films? papier couleur|papier couleur|film de couleur|kleurenfilm|farbbilder|colou?r films?|colou?r prints?|print films?|films?|kleuren"
    r"|c-41( colou?r)?|ap70/|cn-16|135|35mm|iso|asa|speed|colour|color|couleur|high resolution|gen \d)\b"
    r"|\bdx coding.*|- k-mart.*|- walmart branded|\bfor true\b|\bvoor kleurenfoto's",
    re.I,
)


def clean(name):
    """The database's name without search tags, emulsion codes, notes and non-Latin text."""
    s = name.replace("\u2013", "-").replace("\ufffd", "").replace("\u201c", '"').replace("\u201d", '"')
    s = re.sub(r"<[^>]*>", "", s)
    s = re.sub(r'"([^"]*)"', lambda m: m[1] if m[1].isdigit() else " ", s)
    s = s.split("#")[0]
    s = re.sub(r"\([^)]*\)", " ", s)
    s = re.sub(r"\s*-?\s*\bcode\b.*$", "", s, flags=re.I)
    s = "".join(c for c in s if ord(c) < 0x250)
    return " ".join(s.split()).strip(" -,/")


def without_aliases(brand, words):
    """Words that only repeat the brand or the words before them without the space are search aids
    ("Photo Hall ... Photohall", "XLS 100 XLS100")."""
    out = []
    for w in words:
        joined = ["".join(out[i:]).lower() for i in range(len(out))] + [re.sub(r"\W", "", brand).lower()]
        if w.lower() not in joined:
            out.append(w)
    return out


def title(s):
    """Shouting in capitals becomes normal words; short ones (VX, SHR, GBR) stay."""
    return " ".join(w.capitalize() if len(w) > 3 and w.isalpha() and w.isupper() else w for w in s.split())


def speed(*texts):
    """The film speed the texts give: "ISO n" first, else the first number that is a speed."""
    for t in texts:
        m = re.search(rf"\b(?:iso|asa) ?({SPEEDS})(?!\d)|(?<![\d/])({SPEEDS}) ?(?:iso|asa)\b", t, re.I)
        if m:
            return int(m.group(1) or m.group(2))
    for t in texts:
        m = re.search(rf"(?<![\d.])({SPEEDS})(?!\d)", t)
        if m:
            return int(m.group(1))
    return None


def brand_of(s):
    for pat, brand in BRANDS:
        m = re.match(pat, s, re.I)
        if m:
            return brand, s[m.end():].strip(" -/.")
    first, _, rest = s.partition(" ")
    return (first.capitalize() if first.isupper() and len(first) > 4 else first), rest


FUJI = {"hrii": "HR II", "hqii": "HQ II", "hgii": "HG II", "hr": "HR", "hq": "HQ", "hg": "HG", "hgv": "HGV"}


def film(name, info):
    """(brand, type, model, iso) of one database row by the rules."""
    s = clean(name)
    brand, rest = brand_of(s)
    # Fujicolor / Fujichrome and Sakuracolor say the type: keep them for FAMILIES.
    low = (s if brand in ("Fujifilm", "Konica") else rest).lower()
    if brand == "Agfa":
        low = re.sub(r"^(agfa(pan|chrome)?) (?=\D)|^agfacolor (?=[a-z])", "", low)
    iso = speed(s, name)
    for b, pat, kind, model in FAMILIES:
        m = re.search(pat, low) if b == brand else None
        if not m:
            continue
        for i, g in enumerate(m.groups(), 1):
            g = g or ""
            model = model.replace(f"{{{i}}}", (" " if g.startswith(" ") else "") + g.strip().upper())
            words = " ".join(w.upper() if w in ("ii", "iii") else w.capitalize() for w in g.split())
            model = model.replace(f"{{t{i}}}", (" " if g.startswith(" ") else "") + words)
            model = model.replace(f"{{fj{i}}}", FUJI.get(g, g))
        model = " ".join(model.replace("{iso}", str(iso or "")).split())
        return brand, kind, model, KNOWN_ISO.get((brand, model), speed(model) or iso or BRAND_ISO.get(brand))
    # Any other brand: the type only where the name, or what the film is said to be, tells it.
    model = " ".join(FILLER.sub(" ", rest).split()).strip(" -,/&+.")
    model = title(" ".join(without_aliases(brand, model.split())))
    model = re.sub(rf"\b(\w*?({SPEEDS})) \2\b", r"\1", model)
    model = re.sub(rf"^({SPEEDS}) (\w*\1)\b", r"\2", model)
    model = re.sub(rf"\b([A-Z]+) \1({SPEEDS})\b", r"\1 \2", model)
    model = model[:1].upper() + model[1:]
    if iso and str(iso) not in model:
        model = f"{model} {iso}".strip()
    if not model:
        model = title(rest) or "film"
    for text in (name, info):
        kinds = {k for k, r in ((S, SLIDE), (B, BW), (N, NEG)) if r.search(text)}
        if kinds == {B, N} and BW.search(name):
            kinds = {B}  # black and white for the C-41 process
        if len(kinds) == 1:
            return brand, kinds.pop(), model, iso
        if kinds:
            break
    return brand, U, model, iso


def overrides():
    """(film corrections by code, names by code, films without a code) from overrides.tsv; its
    head says the format."""
    rows, names, uncoded = defaultdict(list), {}, []
    with open(os.path.join(HERE, "overrides.tsv"), encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            c = line.split("\t")
            if c[0] == "nocode" and len(c) == 6 and c[3] in (N, B, S):
                uncoded.append((n, c[1].lower(), *c[2:5], None if c[5] == "-" else int(c[5])))
                continue
            code = tuple(int(x) for x in c[1].split("-"))
            if c[0] == "film" and len(c) == 7:
                rows[code].append([c[2].lower(), c[3:], n, False])
            elif c[0] == "drop" and len(c) == 3:
                rows[code].append([c[2].lower(), None, n, False])
            elif c[0] == "name" and len(c) in (3, 4):
                names[code] = (c[2], c[3] if len(c) == 4 else "")
            else:
                sys.exit(f"overrides.tsv:{n}: not understood")
    return rows, names, uncoded


# Who made or sold the film first; other brands on the same code are usually its rebrands.
MAKERS = ["Kodak", "Fujifilm", "Agfa", "Konica", "Ilford", "Harman", "Kentmere", "Ferrania", "Imation", "3M Scotch", "Foma", "Lucky", "ORWO", "Fuda"]
SECOND = ["Perutz", "AgfaPhoto", "Rollei", "Lomography"]
SINGLE_USE = " (single-use camera)"


def full(brand, model):
    """As films.rs `Model::full_name`: a model that carries its brand stands alone (Agfacolor 100)."""
    stem = "Fuji" if brand == "Fujifilm" else brand
    return model if model.lower().startswith(stem.lower()) else f"{brand} {model}"


def join(films):
    """"Kentmere 100 or 400", "Kodak Gold 100 or Gold Plus 100", "Agfa XRG 100 or Perutz SC 100"."""
    films = sorted(films)
    one_brand = len({b for b, _ in films}) == 1
    parts = [full(*films[0])]
    for (b, m), (_, before) in zip(films[1:], films):
        if one_brand:
            head, last = m.rpartition(" ")[0], m.rpartition(" ")[2]
            parts.append(last if head == before.rpartition(" ")[0] and last.isdigit() else m)
        else:
            parts.append(full(b, m))
    return ", ".join(parts[:-1]) + " or " + parts[-1]


KIND = {N: "colour negative", B: "black and white", S: "slide film", U: "film"}


def shared_name(films):
    """(name, iso) for a code that several films share; films: (brand, type, model, iso, current)."""
    isos = {f[3] for f in films}
    iso = next(iter(isos - {None})) if len(isos - {None}) == 1 else None
    pick = films
    for tier in (MAKERS, SECOND):
        top = [f for f in films if f[0] in tier]
        # The others are the maker's film in another box only if nothing speaks against it.
        if top and {f[1] for f in films} - {U} <= {f[1] for f in top} and isos - {None} <= {f[3] for f in top}:
            pick = top
            break
    pick = [f for f in pick if not f[2].endswith(SINGLE_USE)] or pick
    current = [f for f in pick if f[4]]
    if len(current) == 1 and iso and len({(f[0], f[1]) for f in pick}) == 1:
        pick = current
    names = {(f[0], f[2]) for f in pick}
    if len(names) == 1:
        return full(*next(iter(names))), iso
    if len(names) <= 3:
        return join(names), iso
    brands = sorted({f[0] for f in pick})
    kinds = {f[1] for f in pick}
    kind = KIND[next(iter(kinds))] if len(kinds) == 1 else "film"
    if len(brands) <= 2:
        return f"{' or '.join(brands)} {kind}", iso
    return kind[0].upper() + kind[1:], iso


def write(name, head, rows):
    with open(os.path.join(HERE, name), "w", encoding="utf-8", newline="\n") as f:
        f.write(head)
        for r in rows:
            f.write("\t".join("" if c is None else str(c) for c in r) + "\n")


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    with open(sys.argv[1], "rb") as f:
        text = f.read().decode("utf-8-sig", errors="replace")
    fixes, names, uncoded = overrides()
    by_code, no_code = defaultdict(list), []
    for r in csv.DictReader(io.StringIO(text), delimiter=";"):
        d = (r["DX extract"] or "").strip()
        if d.isascii() and d.isdigit() and 16 <= int(d) <= 2047:
            by_code[int(d) >> 4, int(d) & 15].append(r)
        elif r["Name"]:
            r["Name"] = " ".join(r["Name"].replace("\u2019", "'").split())
            no_code.append(r)
    films, shared, count = [], [], 0
    for code in sorted(by_code):
        merged = {}
        for r in by_code[code]:
            count += 1
            name = " ".join((r["Name"] or "").replace("\u2019", "'").split())
            info = " ".join((r["Original Film or informations"] or "").split())
            fix = next((o for o in fixes[code] if name.lower().startswith(o[0])), None)
            if fix:
                fix[3] = True
                if fix[1] is None:
                    continue
            elif NAMELESS.match(name) or re.search(r"uncertain", info, re.I):
                continue
            brand, kind, model, iso = film(name, info)
            if fix:
                b, k, m, i = fix[1]
                brand, kind, model = (new if new != "." else old for new, old in ((b, brand), (k, kind), (m, model)))
                iso = iso if i == "." else (int(i) if i != "-" else None)
            key = (brand, kind, model, iso)
            merged[key] = merged.get(key, False) or (r["Ava"] or "").strip() == "2"
        # A film without a speed is the same film with one.
        for b, k, m, i in [k for k in merged if k[3] is None]:
            same = [o for o in merged if o[:3] == (b, k, m) and o[3] is not None]
            if same:
                merged[same[0]] |= merged.pop((b, k, m, i))
        here = sorted((k + (now,) for k, now in merged.items()), key=lambda f: (f[0].lower(), f[1], f[2].lower(), f[3] or 0))
        films += [(*code, b, k, m, i, "1" if now else "") for b, k, m, i, now in here]
        if code in names:
            shared.append((*code, *names[code]))
        elif len(here) > 1:
            shared.append((*code, *shared_name(here)))
    coded = {(f[2], f[4]) for f in films}
    for n, start, brand, kind, model, iso in uncoded:
        rows = [r for r in no_code if r["Name"].lower().startswith(start)]
        if not rows or (brand, model) in coded:
            sys.exit(f"overrides.tsv:{n}: " + ("matches no row without a code" if not rows else "the film is in the list with a code"))
        now = any((r["Ava"] or "").strip() == "2" for r in rows)
        films.append(("", "", brand, kind, model, iso, "1" if now else ""))
    for code in fixes:
        for o in fixes[code]:
            if not o[3]:
                sys.exit(f"overrides.tsv:{o[2]}: matches no row of the database")
    note = "# Derived from The Big Film Database, (c) 2018 Dxdatabase, CC BY-SA 4.0; see NOTICE.md. Made by make_films.py.\n"
    write("films.tsv", note + "# product, generation (both empty: no DX code), brand, type (n b s ?), model, ISO, 1 = still sold\n", films)
    write("shared.tsv", note + "# Codes several films share: product, generation, name, ISO (empty: the films' speeds differ)\n", shared)
    print(f"{count} rows, {len({f[:2] for f in films if f[0]})} codes -> {len(films) - len(uncoded)} films, {len(shared)} shared codes; {len(uncoded)} films without a code")


if __name__ == "__main__":
    main()
