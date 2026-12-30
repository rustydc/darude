// Loaded only for a PDF. Use Mozilla's virtualized viewer and text layer,
// with no scripting manager, external destinations or remote document service.
import { getDocument, GlobalWorkerOptions, AnnotationMode } from "pdfjs-dist";
import { EventBus, PDFViewer, PDFLinkService, PDFFindController } from "pdfjs-dist/web/pdf_viewer.mjs";
import "pdfjs-dist/web/pdf_viewer.css";
GlobalWorkerOptions.workerSrc = new URL("./pdf.worker.mjs", import.meta.url).href;

export function attach(container, url, update) {
  const eventBus = new EventBus();
  const linkService = new PDFLinkService({ eventBus });
  linkService.externalLinkEnabled = false;
  const findController = new PDFFindController({ eventBus, linkService });
  const viewer = new PDFViewer({
    container,
    eventBus,
    linkService,
    findController,
    annotationMode: AnnotationMode.ENABLE,
    maxCanvasPixels: 12_000_000,
  });
  linkService.setViewer(viewer);
  const task = getDocument({
    url: new URL(url, document.baseURI).href,
    isEvalSupported: false,
    wasmUrl: new URL("./", import.meta.url).href,
    useWorkerFetch: true,
    enableXfa: false,
    rangeChunkSize: 1024 * 1024,
  });
  let stopped = false;
  const fit = (preset = "page-width") => {
    viewer.currentScaleValue = preset;
  };
  const resize = new ResizeObserver(() => {
    if (["page-fit", "page-width", "auto"].includes(viewer.currentScaleValue))
      fit(viewer.currentScaleValue);
    viewer.update();
  });
  eventBus.on("pagesinit", () => {
    viewer.currentScaleValue = "auto";
    update({ total: viewer.pagesCount, page: 1 });
    resize.observe(container);
  });
  eventBus.on("pagechanging", (e) => update({ page: e.pageNumber }));
  eventBus.on("scalechanging", (e) => update({ scale: Math.round(100 * e.scale) }));
  for (const event of ["updatefindmatchescount", "updatefindcontrolstate"]) {
    eventBus.on(event, (e) => update({ matches: e.matchesCount }));
  }
  eventBus.on("pagerendered", (e) => {
    if (e.error) update({ error: "This page could not be rendered." });
  });
  task.promise
    .then((doc) => {
      if (stopped) return;
      linkService.setDocument(doc);
      viewer.setDocument(doc);
    })
    .catch((e) => {
      if (!stopped)
        update({
          error:
            e.name === "PasswordException"
              ? "This PDF is password protected. Download it to unlock it."
              : "Unable to open this PDF.",
        });
    });
  return {
    go(n) {
      if (n >= 1 && n <= viewer.pagesCount) viewer.currentPageNumber = n;
    },
    zoom(steps) {
      viewer.updateScale({ steps });
    },
    fit,
    rotate() {
      viewer.pagesRotation = (viewer.pagesRotation + 90) % 360;
    },
    find(query, again = false, back = false) {
      eventBus.dispatch("find", {
        source: viewer,
        type: again ? "again" : "",
        query,
        highlightAll: true,
        caseSensitive: false,
        entireWord: false,
        findPrevious: back,
        matchDiacritics: false,
      });
    },
    destroy() {
      stopped = true;
      resize.disconnect();
      viewer.setDocument(null);
      linkService.setDocument(null);
      task.destroy();
    },
  };
}
