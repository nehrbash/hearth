(use-modules (launcher-ui) (json))

(define (fixture mode entries)
  (let ((model (make-launcher-ui mode)) (request #f))
    (define (send value) (set! request value))
    (launcher-request! model send)
    (launcher-message! model
      `((type . "result") (request_id . ,(assoc-ref request 'request_id))
        (status . "applied") (entries . ,entries)) send)
    (call-with-output-file (string-append "artifacts/utility-" mode ".nodes.json")
      (lambda (port) (display (scm->json-string (launcher-nodes model)) port)))))

(fixture "clipboard"
  #(((id . "1") (preview . "A synthetic clipboard entry") (binary . #f))
    ((id . "2") (preview . "Second sample — Unicode text") (binary . #f))
    ((id . "3") (preview . "[image/png · 320 KiB]") (binary . #t))))
(fixture "emoji"
  #(((glyph . "🌳") (keywords . "deciduous tree woodland"))
    ((glyph . "🌲") (keywords . "evergreen tree forest"))
    ((glyph . "🍄") (keywords . "mushroom toadstool"))))
