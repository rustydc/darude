// Original vector stamps. Coordinates stay in world space, including at export.
"use strict";
const stamps = {
  alpine: [560, 350],
  coffee: [146, 143],
  fire: [154, 166],
  flight: [218, 110],
  spark: [40, 44],
  heart: [54, 48],
  flick: [58, 52],
  turn: [106, 80],
  loop: [125, 87],
  underline: [377, 21],
  tape: [94, 27],
};
function stamp(c, id, w, h, ink) {
  if (!Object.hasOwn(stamps, id)) return;
  const [sw, sh] = stamps[id];
  c.scale(w / sw, h / sh);
  const dark = "#202833",
    cream = "#fffbea",
    pine = "#206357",
    mint = "#87c9ab",
    orange = "#ff753e",
    gold = "#ffbf3d",
    blue = "#a8dce3";
  function path(d, fill = "", line = dark, t = 3.4) {
    const p = new Path2D(d);
    if (fill) {
      c.fillStyle = fill;
      c.fill(p);
    }
    if (line) {
      c.strokeStyle = line;
      c.lineWidth = t;
      c.stroke(p);
    }
  }
  function line(d, color = dark, n = 3.3) {
    path(d, "", color, n);
  }
  function dot(x, y, r, color) {
    c.fillStyle = color;
    c.beginPath();
    c.arc(x, y, r, 0, Math.PI * 2);
    c.fill();
  }
  function tree(x, y, s, lit) {
    c.save();
    c.translate(x, y);
    c.scale(s, s);
    path("M-4 -1L-2 -50L5 -51L6 0Z", "#be7746", dark, 3);
    path(
      "M0 -150Q-9 -122 -24 -105L-12 -107Q-21 -88 -33 -79L-18 -81Q-29 -61 -42 -50L-22 -53Q-34 -33 -49 -23Q-31 -20 -24 -24L-28 -19L-6 -22L0 -19Q16 -18 23 -23L19 -18L48 -23Q33 -36 23 -52L40 -51Q25 -66 18 -82L33 -79Q18 -97 12 -108L22 -106Q8 -127 0 -150Z",
      lit ? mint : pine,
      dark,
      3.7,
    );
    path(
      "M-1 -143L-1 -22L19 -24L16 -21L41 -25L17 -55L33 -54L12 -85L26 -84L7 -111L17 -109Z",
      lit ? "#54a78b" : "#124741",
      "",
    );
    line(
      "M1 -14L0 -119M-11 -95L0 -87L10 -97M-20 -66L0 -55L17 -70M-15 -42L1 -36L26 -48",
      lit ? dark : "#a6d69a",
      2.7,
    );
    c.restore();
  }
  switch (id) {
    case "alpine":
      // Far ridge, morning sun, water and a row of distant firs.
      dot(335, 78, 53, "#ffb83a");
      line("M331 12L330 1M361 16L366 4M386 34L398 22M399 63L417 57M304 20L298 10M282 39L270 30", orange, 5);
      path("M53 144L124 85L143 99L213 26Q217 21 221 28L295 109L353 53Q359 47 363 52L463 151Z", "#b2d6e9");
      path("M218 27L220 64L198 99L205 97L172 138L117 143Z", "#76b1cf", "");
      path("M357 53L334 106L307 107L321 89Z", "#76b1cf", "");
      path(
        "M164 77L213 26Q217 21 221 28L265 76L239 65L237 80L217 58L201 79L196 64L170 79Z",
        "#fffdf4",
        dark,
        2.9,
      );
      path("M318 86L353 53Q359 47 363 52L404 94L376 82L375 93L353 74L345 87L341 77Z", cream, dark, 2.9);
      line("M233 89L259 119M246 89L265 107M336 104L345 96M177 91L151 117M172 106L161 120", dark, 2.2);
      path("M75 151Q140 123 209 134Q268 143 349 115Q408 99 483 142L500 197L57 200Z", "#68b19e");
      for (let i = 0; i < 32; i++) {
        const x = 96 + i * 12,
          y = 151 + Math.sin(i * 0.74) * 8,
          a = 8 + ((i * 23) % 17);
        path("M" + x + " " + y + "l6 -" + a + "l7 " + a + "Z", "#327e70", "");
      }
      path("M52 152Q186 154 257 150Q367 145 508 151L486 222L62 229Z", "#91deda", dark, 2.7);
      line(
        "M185 170L214 169M140 183L174 181M356 170L391 168M331 176L349 176M398 197L420 198M99 161L124 162",
        "#fffdf6",
        4,
      );
      line("M305 159L341 158M181 191L225 188M373 184L406 184", "#37898b", 2.5);
      line(
        "M66 44Q78 41 84 53Q87 38 103 36M114 64Q122 62 127 69Q129 60 137 59M429 31Q443 29 447 40Q452 24 464 25",
        dark,
        3.4,
      );
      path(
        "M30 236Q62 196 136 213Q195 216 251 212Q317 194 387 208Q478 191 533 235L523 263Q492 295 342 314L122 298L36 270Z",
        "#cfe49b",
        "",
      );
      line("M22 251Q65 208 148 213M373 215Q481 185 538 247", dark, 3);
      tree(454, 227, 1.19, false);
      tree(511, 251, 0.87, true);
      tree(118, 218, 1.03, true);
      tree(65, 245, 1.25, false);
      tree(144, 244, 0.69, false);
      // Pegs, guylines, canvas seams, flap, floor and a rolled blanket.
      path("M117 293Q242 257 449 264Q477 283 426 296L221 318L131 309Z", "#9dbd79", "");
      line("M244 133L96 282M353 133L480 269M87 271L97 288M488 256L479 274", dark, 3.2);
      path("M236 122Q311 138 362 126Q389 202 456 273Q354 278 326 300Z", orange, dark, 4.4);
      path("M250 132L266 147Q321 160 369 148L362 128Q312 139 250 132Z", "#ff9b48", "");
      path("M320 289Q392 270 444 260L456 273Q391 279 326 300Z", "#d74327", dark, 2.7);
      path("M116 291Q173 227 236 122Q262 188 333 302Q211 307 116 291Z", "#ffbf39", dark, 4.7);
      path("M236 122Q226 168 215 212L137 288L116 291Q173 227 236 122Z", "#ffdc77", "");
      line("M116 291Q173 227 236 122L244 106M227 109L243 136M353 114L366 132", dark, 4);
      path("M165 295Q212 247 232 161Q249 225 296 301Z", "#29303c", dark, 3.5);
      path("M232 162Q231 226 226 248L168 295Q214 234 232 162Z", "#fff2b7", dark, 3);
      path("M232 162Q250 215 268 232L294 299L236 249Z", "#ff9030", dark, 3);
      path("M194 300Q198 277 218 278L249 280Q261 280 266 300Z", "#f17d61");
      line("M218 281L217 296M247 283L249 295M118 291Q192 303 332 302", dark, 3);
      line("M305 150Q333 210 385 273M353 149L388 220M365 198L392 245", "#a13e27", 2.6);
      path("M236 121L238 84L287 99L238 105L238 87Z", "#fa6241", dark, 3.5);
      for (const [x, y] of [
        [15, 278],
        [79, 302],
        [139, 331],
        [330, 328],
        [454, 309],
        [516, 282],
        [391, 341],
      ]) {
        c.save();
        c.translate(x, y);
        line("M0 0L-6 -9M5 -3L6 -16M11 -3L19 -9", pine, 3.5);
        c.restore();
      }
      line("M36 262L66 264M178 320L198 321M282 331L301 331M397 302L417 299M468 237L479 236", dark, 3);
      path("M99 324Q106 307 121 324Z M480 287Q499 262 505 285Z", "#b9c7bd", dark, 3);
      break;
    case "coffee":
      line("M33 39C56 25 22 20 40 6M60 34C80 19 47 15 66 2M82 39C98 24 74 22 88 11", dark, 4);
      path("M96 70C152 37 161 117 95 111L94 97C139 106 134 63 100 84Z", "#fbfffc", dark, 4.4);
      path("M10 54Q56 60 107 54L102 111Q101 132 59 132Q16 131 15 113Z", "#77c9df", dark, 4.5);
      path("M12 56Q61 42 106 55Q99 72 12 56Z", cream, dark, 4);
      path("M18 57Q63 49 98 58Q56 65 18 57", "#905337", "");
      line("M16 111Q47 126 101 115M7 138L110 139M117 136L130 135", dark, 3);
      line("M25 72L28 98", "#edf8ed", 4);
      path("M44 82C42 67 60 78 60 82C74 64 88 84 60 102Q47 92 44 82Z", cream, dark, 2.9);
      break;
    case "fire":
      path("M10 138L134 113Q149 116 145 135L25 162Q5 159 10 138Z", "#aa6d48", dark, 4);
      path("M24 110L137 143L129 163L17 130Q6 115 24 110Z", "#d39561", dark, 4);
      dot(132, 153, 11, dark);
      dot(132, 153, 7, "#ffcd87");
      line("M34 121L59 128M78 141L103 148M26 149L52 143", dark, 3);
      path(
        "M65 130C12 121 27 71 38 63Q37 81 50 83C43 47 87 47 78 6Q116 36 103 78Q117 74 121 56C148 108 107 142 65 130Z",
        orange,
        dark,
        4.4,
      );
      path("M67 125C44 106 67 96 66 80Q77 88 77 96Q94 85 89 68C117 107 99 137 67 125Z", "#ffdb4c", dark, 2.7);
      line("M37 40L26 24M15 70L6 66M113 27L121 11M134 39L147 29", orange, 5.4);
      break;
    case "flight":
      c.setLineDash([8, 8]);
      line("M3 100Q78 91 90 55C101 19 37 40 65 70Q89 96 155 49", dark, 2.8);
      c.setLineDash([]);
      path("M133 35L215 4L185 71L163 48Z", "#fdfcf8", dark, 3.5);
      path("M164 47L215 4L175 55L153 72Z", "#99baff", dark, 3);
      break;
    case "tape":
      path("M1 4L89 1L87 4L93 7L90 12L93 16L89 20L94 24L4 27L6 23L1 19L4 15L1 12L5 9Z", "#e2d1b794", "");
      break;
    case "spark":
      path("M20 2Q22 18 38 22Q22 24 19 42Q17 25 2 23Q18 18 20 2Z", gold, ink, 3.3);
      break;
    case "heart":
      path("M26 46C-23 11 18 -10 26 15C44 -13 76 13 26 46Z", "#ff8c88", ink, 3.3);
      break;
    case "flick":
      line("M5 43L24 42M10 14L30 27M40 3L45 18", ink, 6);
      break;
    case "turn":
      line("M3 7Q86 -11 93 74M72 57L94 76L103 46", ink, 4);
      break;
    case "loop":
      line("M3 82Q57 82 62 37C64 7 24 38 42 51Q72 70 117 6M96 12L118 4L119 29", ink, 4);
      break;
    case "underline":
      path("M0 12Q136 -6 375 8Q384 11 364 15Q150 6 32 18Q2 20 0 12Z", ink, "");
      break;
  }
}
