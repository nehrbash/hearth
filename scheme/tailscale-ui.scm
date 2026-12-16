(define-module (tailscale-ui)
  #:use-module (ui)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (make-tailscale-ui tailscale-ui-update! tailscale-ui-activate! tailscale-ui-input!
            tailscale-ui-nodes tailscale-ui-data tailscale-ui-status tailscale-ui-page))

(define page-size 8)
(define max-peers 48)

(define (field value key) (and (list? value) (ui-field value key)))
(define (text-field value key)
  (let ((text (field value key))) (if (string? text) text "")))

(define-record-type <tailscale-ui>
  (%make-tailscale-ui info peers status page pending)
  tailscale-ui?
  (info info set-info!)
  (peers peers set-peers!)
  (status tailscale-ui-status set-status!)
  (page tailscale-ui-page set-page!)
  (pending pending set-pending!))

(define (make-tailscale-ui)
  (%make-tailscale-ui #f '() "Loading Tailscale…" 0 #f))

(define (pages model)
  (max 1 (quotient (+ (length (peers model)) (- page-size 1)) page-size)))

(define (strings value)
  (filter string? (cond ((vector? value) (vector->list value)) ((list? value) value) (else '()))))

(define (parse-peer peer)
  (and (list? peer)
       (list (text-field peer "name") (text-field peer "ip")
             (eq? #t (field peer "online")) (eq? #t (field peer "exit_node"))
             (eq? #t (field peer "exit_available")) (text-field peer "connection"))))

(define (peer-name peer) (list-ref peer 0))
(define (peer-ip peer) (list-ref peer 1))
(define (peer-online? peer) (list-ref peer 2))
(define (peer-exit? peer) (list-ref peer 3))
(define (peer-offered? peer) (list-ref peer 4))
(define (peer-connection peer) (list-ref peer 5))

(define (error-text model) (and (info model) (field (info model) "error")))
(define (error? model) (string? (error-text model)))
(define (state model) (if (info model) (text-field (info model) "state") "Unknown"))
(define (busy? model) (and (info model) (eq? #t (field (info model) "busy"))))
(define (action-error model)
  (and (info model) (let ((text (field (info model) "action_error"))) (and (string? text) text))))
(define (running? model) (and (info model) (not (error? model)) (equal? (state model) "Running")))
(define (actionable? model) (and (info model) (not (error? model)) (not (busy? model)) (not (pending model))))
(define (exit-active? model) (any peer-exit? (peers model)))

(define (status-line model)
  (let ((data (info model)))
    (cond
      ((not data) "Loading Tailscale…")
      ((error? model) (error-text model))
      ((running? model)
       (string-join (filter (lambda (part) (not (string-null? part)))
                            (list "Connected" (text-field data "name") (text-field data "ip")
                                  (text-field data "tailnet")))
                    " · "))
      (else (state model)))))

(define (message-line model)
  (let ((data (info model)))
    (cond
      ((action-error model) => (lambda (text) (cons text 'danger)))
      ((and data (pair? (strings (field data "health"))))
       (cons (string-join (strings (field data "health")) " · ") 'text-muted))
      ((and data (not (string-null? (text-field data "auth_url"))))
       (cons (text-field data "auth_url") 'text-muted))
      (else #f))))

(define (tailscale-ui-update! model message)
  (let ((type (field message "type")))
    (cond
      ((equal? type "status")
       (let ((raw (field message "peers")))
         (set-info! model message)
         (set-peers! model (take-up-to (filter-map parse-peer
                                                    (cond ((vector? raw) (vector->list raw))
                                                          ((list? raw) raw)
                                                          (else '())))
                                       max-peers))
         (set-pending! model #f)
         (set-status! model (status-line model))
         (set-page! model (min (tailscale-ui-page model) (- (pages model) 1)))
         #t))
      ((equal? type "unavailable")
       (set-pending! model #f)
       (set-status! model "Tailscale service unavailable")
       #t)
      (else #f))))

(define (take-up-to items count)
  (if (> (length items) count) (take items count) items))

(define (indexed key prefix)
  (and (string? key) (string-prefix? prefix key)
       (let ((index (string->number (substring key (string-length prefix)))))
         (and (exact-integer? index) (>= index 0) index))))

(define (request! model send request)
  (send request)
  (set-pending! model #t)
  #t)

(define (tailscale-ui-activate! model key send)
  (let ((exit (indexed key "tailscale-exit-")))
    (cond
      ((equal? key "tailscale-previous")
       (and (> (tailscale-ui-page model) 0)
            (begin (set-page! model (- (tailscale-ui-page model) 1)) #t)))
      ((equal? key "tailscale-next")
       (and (< (tailscale-ui-page model) (- (pages model) 1))
            (begin (set-page! model (+ (tailscale-ui-page model) 1)) #t)))
      ((equal? key "tailscale-toggle")
       (and (actionable? model) (request! model send '((type . "toggle")))))
      ((equal? key "tailscale-exit-clear")
       (and (actionable? model) (exit-active? model)
            (request! model send '((type . "exit_node") (ip . "")))))
      ((and exit (actionable? model) (< exit (length (peers model)))
            (peer-offered? (list-ref (peers model) exit)))
       (let ((peer (list-ref (peers model) exit)))
         (request! model send `((type . "exit_node") (ip . ,(if (peer-exit? peer) "" (peer-ip peer)))))))
      (else #f))))

(define (tailscale-ui-input! model message send)
  (let ((event (field message "event")) (name (field message "name")))
    (cond
      ((equal? event "activate") (tailscale-ui-activate! model (field message "key") send))
      ((and (equal? event "keypress") (member name '("Left" "Page_Up")))
       (tailscale-ui-activate! model "tailscale-previous" send))
      ((and (equal? event "keypress") (member name '("Right" "Page_Down")))
       (tailscale-ui-activate! model "tailscale-next" send))
      (else #f))))

(define (tailscale-ui-data model) '((surface . "tailscale")))

(define (clip text limit)
  (if (> (string-length text) limit) (string-append (substring text 0 (- limit 1)) "…") text))

(define (tailscale-ui-nodes model)
  (let ((nodes '()) (muted (theme-color 'text-muted)) (text-color (theme-color 'text))
        (first (* (tailscale-ui-page model) page-size)))
    (define (add node) (set! nodes (cons node nodes)))
    (define (label key x y w h text size color)
      (add `((key . ,key) (kind . "text") (order . 2) (bounds . ,(vector x y w h))
             (text . ,text) (font_size . ,size) (color . ,color))))
    (add `((key . "background") (kind . "rect") (bounds . #(0 0 720 760))
           (color . ,(theme-color 'background))))
    (add `((key . "tailscale-focus") (kind . "rect") (bounds . #(0 0 1 1))
           (color . ,(theme-color 'background)) (input . #t) (autofocus . #t)))
    (label "tailscale-title" 24 18 480 38 "Tailscale" (assq-ref font-size 'extra-large) text-color)
    (label "tailscale-status" 24 62 480 26 (clip (tailscale-ui-status model) 60)
           (assq-ref font-size 'larger) muted)
    (let ((line (message-line model)))
      (when line
        (label "tailscale-message" 24 92 672 26 (clip (car line) 90)
               (assq-ref font-size 'normal) (theme-color (cdr line)))))
    (for-each add (scene-button-nodes "tailscale-toggle" 520 18 176 40
                                      (if (running? model) "Disconnect" "Connect")
                                      (actionable? model) 'primary
                                      #:text-size (assq-ref font-size 'larger)))
    (when (exit-active? model)
      (for-each add (scene-button-nodes "tailscale-exit-clear" 520 64 176 40 "Stop exit node"
                                        (actionable? model) 'surface
                                        #:text-size (assq-ref font-size 'normal))))
    (for-each
      (lambda (slot)
        (let ((index (+ first slot)))
          (when (< index (length (peers model)))
            (let* ((peer (list-ref (peers model) index)) (y (+ 132 (* slot 64)))
                   (suffix (number->string index)))
              (add `((key . ,(string-append "tailscale-card-" suffix)) (kind . "rect")
                     (bounds . ,(vector 24 y 672 56))
                     (color . ,(theme-color (if (peer-exit? peer) 'primary-soft 'surface)))))
              (label (string-append "tailscale-name-" suffix) 36 (+ y 5) 320 26
                     (clip (peer-name peer) 28) (assq-ref font-size 'larger) text-color)
              (label (string-append "tailscale-detail-" suffix) 36 (+ y 31) 320 20
                     (string-join (filter (lambda (part) (not (string-null? part)))
                                          (list (peer-ip peer) (peer-connection peer)))
                                  " · ")
                     (assq-ref font-size 'normal) muted)
              (label (string-append "tailscale-tag-" suffix) 380 (+ y 16) 90 24
                     (if (peer-online? peer) "Online" "Offline") (assq-ref font-size 'normal)
                     (if (peer-online? peer) text-color muted))
              (when (peer-offered? peer)
                (for-each add (scene-button-nodes (string-append "tailscale-exit-" suffix)
                                                  540 (+ y 8) 144 40 "Exit node"
                                                  (actionable? model)
                                                  (if (peer-exit? peer) 'primary 'surface)
                                                  #:text-size (assq-ref font-size 'normal)))))))
        )
      (iota page-size))
    (when (> (pages model) 1)
      (for-each add (scene-button-nodes "tailscale-previous" 24 704 140 40 "Previous"
                                        (> (tailscale-ui-page model) 0) 'surface
                                        #:text-size (assq-ref font-size 'larger)))
      (label "tailscale-page" 180 712 200 24
             (format #f "Page ~a of ~a" (+ 1 (tailscale-ui-page model)) (pages model))
             (assq-ref font-size 'normal) muted)
      (for-each add (scene-button-nodes "tailscale-next" 556 704 140 40 "Next"
                                        (< (tailscale-ui-page model) (- (pages model) 1)) 'surface
                                        #:text-size (assq-ref font-size 'larger))))
    (list->vector (reverse nodes))))
