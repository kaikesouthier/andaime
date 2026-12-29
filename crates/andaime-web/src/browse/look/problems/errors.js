// An error where the page should be.
({ short }, { asked, add, words, CONTROLS, CODE, inside }, { said, boxed }) => {
  // Whoever did something on the page before looking may have come to see just that.
  const FAILS = [
    /\b(?:failed|unable) to (?:load|fetch|get|reach|connect|retrieve)\b/i, /\b(?:could ?n[o'’]t|could not|cannot|can['’]t) (?:be )?(?:load|fetch|reach|connect|retriev)\w*/i,
    /\brequest failed\b/i, /\bsomething went wrong\b/i, /\binternal server error\b/i, /\b(?:kan|kon|kunnen|konden)\b.{0,50}\bniet\b.{0,20}\b(?:laden|geladen|ophalen|opgehaald|bereiken|bereikt)\b/i,
    /\ber (?:is|ging) iets (?:mis|fout)/i, /\bn[ãa]o (?:foi poss[íi]vel|conseguimos|p[ôo]de|puderam)\b.{0,40}\b(?:carreg|obter|busc|conect)/i, /\b(?:algo deu errado|falha ao (?:carregar|buscar|obter))\b/i,
    /\bkonnten? .{0,50}\bnicht (?:geladen|abgerufen|erreicht)\b/i, /\betwas ist schief\s?gelaufen\b/i, /\bno se (?:pudo|pudieron|ha podido) (?:cargar|obtener|conectar)/i, /\balgo (?:sali[óo]|ha ido) mal\b/i,
    /\bimpossible de (?:charger|r[ée]cup[ée]rer|joindre)\b/i, /\bune erreur (?:est survenue|s['’]est produite)\b/i, /\bimpossibile caricare\b/i, /\bsi [èe] verificato un errore\b/i,
  ];
  if (!asked) {
    const failing = words.filter((t) => {
      if (t.words.length > 160 || t.el.closest(`${CODE}, article, [aria-hidden=true], ${CONTROLS}`) || !FAILS.some((f) => f.test(t.words))) return false;
      // A sentence about errors in a text is none.
      return t.el.closest('[role=alert], [role=status], [class*="error" i], [class*="alert" i], [class*="danger" i], [class*="fail" i]') ||
        boxed.some((f) => inside(t.el, f.el) && said(f.el).reduce((n, p) => n + p.words.length, 0) < 220);
    });
    add("error_shown", failing.length ? [failing] : [], (all) => `the page says ${all.slice(0, 2).map((t) => `"${short(t.words, 60)}"`).join(" and ")}: nobody has seen yet how ` +
      "it looks when it works. Give it the data it needs (the recipe, a seed, a stand-in for the service), then look again. If the error is what you came to see, all is well");
  }
}
