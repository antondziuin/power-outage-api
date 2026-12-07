"use strict";

(() => {
  const swagger = document.getElementById("swagger-ui");
  if (swagger) {
    window.ui = SwaggerUIBundle({
      url: swagger.dataset.openapiUrl,
      dom_id: "#swagger-ui",
      deepLinking: true,
      presets: [SwaggerUIBundle.presets.apis],
      layout: "BaseLayout",
      validatorUrl: null,
      persistAuthorization: false,
      // Disable URL configuration overrides so links cannot replace the spec
      // or direct this authenticated UI to a third-party service.
      queryConfigEnabled: false,
    });
    return;
  }

  const redoc = document.getElementById("redoc-container");
  if (redoc) {
    Redoc.init(redoc.dataset.openapiUrl, {
      untrustedSpec: true,
      theme: {
        typography: {
          fontFamily: "Arial, sans-serif",
          headings: { fontFamily: "Arial, sans-serif" },
          code: { fontFamily: "monospace" },
        },
      },
    }, redoc);
  }
})();
