(define-module (cheatsheet-ui)
  #:use-module (ui)
  #:use-module (text-editor)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (woodland-frame)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (make-cheatsheet-ui cheatsheet-inventory! cheatsheet-open! cheatsheet-closed?
            cheatsheet-input! cheatsheet-pointer! cheatsheet-viewport! cheatsheet-query
            cheatsheet-selected cheatsheet-status cheatsheet-count cheatsheet-truncated?
            cheatsheet-scroll cheatsheet-view cheatsheet-nodes cheatsheet-data))

(define max-bindings 1024)
(define max-key-length 128)
(define max-description-length 512)
(define max-group-length 128)
(define max-query-length 128)
(define max-total-text 262144)
(define group-height 26)
(define row-height 34)
(define group-gap 18)
(define column-gap 24)
(define panel-padding-top 18)
(define panel-padding-bottom 24)
(define panel-gap 10)
(define title-height 40)
(define search-height 40)
(define status-height 24)
(define footer-height 20)

(define (field value key)
  (and (list? value) (ui-field value key)))

(define (clean-text value)
  (string-join (string-tokenize value) " "))

(define-record-type <cheatsheet-ui>
  (%make-cheatsheet-ui bindings editor selected scroll scroll-seq width height truncated malformed?
                       status view closed?)
  cheatsheet-ui?
  (bindings bindings set-bindings!)
  (editor editor)
  (selected cheatsheet-selected set-selected!)
  (scroll cheatsheet-scroll %set-scroll!)
  (scroll-seq scroll-seq set-scroll-seq!)
  (width width set-width!)
  (height height set-height!)
  (truncated cheatsheet-truncated? set-truncated!)
  (malformed? malformed? set-malformed!)
  (status cheatsheet-status set-status!)
  (view view set-view!)
  (closed? cheatsheet-closed? set-closed!))

(define (make-cheatsheet-ui)
  (%make-cheatsheet-ui '() (make-text-editor) #f 0 0 1200 800 #f #f
                       "Waiting for keybind inventory" 0 #t))

;; Rust owns the wheel offset; the model's scroll is only the offset it last asked for,
;; and a new sequence number makes Rust apply it again.
(define (set-scroll! model value)
  (unless (= value (cheatsheet-scroll model))
    (%set-scroll! model value)
    (set-scroll-seq! model (+ 1 (scroll-seq model)))))

(define (reset-scroll! model)
  (%set-scroll! model 0)
  (set-scroll-seq! model (+ 1 (scroll-seq model))))

(define (cheatsheet-query model)
  (editor-text (editor model)))

(define (cheatsheet-count model)
  (length (bindings model)))

(define (cheatsheet-data model)
  `((sensitive . #t) (surface . "cheatsheet")
    (status . ,(cheatsheet-status model))
    (count . ,(cheatsheet-count model))
    (truncated . ,(cheatsheet-truncated? model))))

(define (field-string value key limit)
  (let ((raw (field value key)))
    (and (string? raw) (<= (string-length raw) limit)
         (let ((text (clean-text raw)))
           (and (not (string-null? text)) text)))))

(define (normalize-inventory value)
  (let ((rows '()) (group-ids '()) (text-size 0) (malformed? #f) (truncated? #f))
    (define (group-id name)
      (let ((known (assoc name group-ids)))
        (if known
            (cdr known)
            (let ((id (format #f "group-~a" (length group-ids))))
              (set! group-ids (append group-ids (list (cons name id))))
              id))))
    (define (append-row! item index)
      (let* ((key (field-string item "key" max-key-length))
             (description (field-string item "desc" max-description-length))
             (raw-group (field item "group"))
             (group (cond ((not raw-group) "Other")
                          ((and (string? raw-group) (<= (string-length raw-group) max-group-length))
                           (let ((text (clean-text raw-group))) (if (string-null? text) "Other" text)))
                          (else #f))))
        (if (and key description group)
            (let ((size (+ (string-length key) (string-length description) (string-length group))))
              (if (> (+ text-size size) max-total-text)
                  (begin (set! truncated? #t) #f)
                  (begin
                    (set! text-size (+ text-size size))
                    (set! rows
                      (cons `((id . ,(format #f "bind-~a" index))
                              (key . ,key) (desc . ,description) (group . ,group)
                              (group_id . ,(group-id group))) rows))
                    #t)))
            (begin (set! malformed? #t) #t))))
    (define (finish valid?)
      (values (reverse rows) truncated? malformed? valid?))
    (cond
      ((vector? value)
       (let loop ((index 0))
         (cond
           ((or (= index (vector-length value)) truncated?) (finish #t))
           ((= index max-bindings)
            (set! truncated? #t)
            (finish #t))
           ((append-row! (vector-ref value index) index) (loop (+ index 1)))
           (else (finish #t)))))
      ((list? value)
       (let loop ((rest value) (index 0))
         (cond
           ((or (null? rest) truncated?) (finish #t))
           ((= index max-bindings)
            (set! truncated? #t)
            (finish #t))
           ((append-row! (car rest) index) (loop (cdr rest) (+ index 1)))
           (else (finish #t)))))
      (else (finish #f)))))

(define (status-for rows truncated? malformed? valid?)
  (if (not valid?)
      "Keybind inventory unavailable"
      (string-append
        (if (null? rows) "No valid keybinds" (format #f "~a keybinds" (length rows)))
        (if truncated? " · inventory capped" "")
        (if malformed? " · malformed rows skipped" ""))))

(define (visible-bindings model)
  (let ((query (string-downcase (string-trim-both (cheatsheet-query model)))))
    (if (string-null? query)
        (bindings model)
        (filter (lambda (binding)
                  (string-contains
                    (string-downcase
                      (string-append (field binding "key") " " (field binding "desc")))
                    query))
                (bindings model)))))

(define (groups-for items)
  (let loop ((rest items) (groups '()))
    (if (null? rest)
        groups
        (let* ((item (car rest))
               (name (field item "group"))
               (known (assoc name groups)))
          (if known
              (begin
                (set-cdr! known (append (cdr known) (list item)))
                (loop (cdr rest) groups))
              (loop (cdr rest) (append groups (list (cons name (list item))))))))))

(define (minimum-column heights)
  (let loop ((index 1) (best 0))
    (if (= index (vector-length heights))
        best
        (loop (+ index 1) (if (< (vector-ref heights index) (vector-ref heights best)) index best)))))

(define (find-map proc items)
  (let loop ((rest items))
    (and (pair? rest) (or (proc (car rest)) (loop (cdr rest))))))

(define (group-layout model)
  (let ((heights (vector 0 0 0)) (layouts '())
        (groups (groups-for (visible-bindings model))))
    (for-each
      (lambda (group)
        (let* ((items (cdr group))
               (column (minimum-column heights))
               (top (vector-ref heights column))
               (height (+ group-height (* row-height (length items)) group-gap))
               (group-id (field (car items) "group_id")))
          (set! layouts (cons `((name . ,(car group)) (items . ,items)
                                (column . ,column) (top . ,top) (height . ,height)
                                (id . ,group-id)) layouts))
          (vector-set! heights column (+ top height))))
      groups)
    (values (reverse layouts) (apply max (vector->list heights)))))

(define (panel-width model) (max 320 (min 1180 (- (width model) 32))))
(define (panel-height model) (max 280 (min 900 (- (height model) 32))))

;; Height left for the list once the fixed-height header and footer rows and the gaps
;; between all five rows are taken from the panel.
(define (body-height model)
  (max 64 (- (panel-height model) panel-padding-top panel-padding-bottom
             title-height search-height status-height footer-height (* 4 panel-gap))))

(define (maximum-scroll model)
  (call-with-values (lambda () (group-layout model))
    (lambda (_layouts content-height)
      (max 0 (- content-height (body-height model))))))

(define (clamp-scroll! model)
  (set-scroll! model (max 0 (min (cheatsheet-scroll model) (maximum-scroll model)))))

(define (selected-position model)
  (let ((selected (cheatsheet-selected model)))
    (and selected
         (call-with-values (lambda () (group-layout model))
           (lambda (layouts _content-height)
             (find-map
               (lambda (layout)
                 (let* ((items (field layout "items"))
                        (index (list-index (lambda (item) (equal? selected (field item "id"))) items)))
                   (and index (+ (field layout "top") group-height (* index row-height)))))
               layouts))))))

(define (ensure-selection-visible! model)
  (let ((top (selected-position model)))
    (when top
      (let ((visible (body-height model)))
        (cond ((< top (cheatsheet-scroll model)) (set-scroll! model top))
              ((> (+ top row-height) (+ (cheatsheet-scroll model) visible))
               (set-scroll! model (- (+ top row-height) visible)))))))
  (clamp-scroll! model))

(define* (select! model binding #:key reveal?)
  (set-selected! model (and binding (field binding "id")))
  (when reveal? (ensure-selection-visible! model))
  (set-view! model (+ 1 (view model))))

(define* (cheatsheet-inventory! model value #:optional (source-truncated? #f))
  (call-with-values (lambda () (normalize-inventory value))
    (lambda (rows capped? malformed-rows? valid?)
      (let* ((truncated? (or capped? (eq? source-truncated? #t)))
             (status (status-for rows truncated? malformed-rows? valid?)))
        (unless (and (equal? rows (bindings model))
                     (eq? truncated? (cheatsheet-truncated? model))
                     (eq? malformed-rows? (malformed? model))
                     (equal? status (cheatsheet-status model)))
          (set-bindings! model rows)
          (set-truncated! model truncated?)
          (set-malformed! model malformed-rows?)
          (set-status! model status)
          (let ((selected (find (lambda (item) (equal? (field item "id") (cheatsheet-selected model)))
                                (visible-bindings model))))
            (unless selected
              (set-selected! model (and (pair? (visible-bindings model))
                                        (field (car (visible-bindings model)) "id")))))
          (clamp-scroll! model)
          (set-view! model (+ 1 (view model))))
        valid?))))

(define (cheatsheet-viewport! model viewport-width viewport-height)
  (unless (and (number? viewport-width) (number? viewport-height)
               (> viewport-width 0) (> viewport-height 0))
    (error "Invalid cheatsheet viewport" viewport-width viewport-height))
  (unless (and (= viewport-width (width model)) (= viewport-height (height model)))
    (set-width! model viewport-width)
    (set-height! model viewport-height)
    (clamp-scroll! model)
    (ensure-selection-visible! model)
    (set-view! model (+ 1 (view model))))
  (view model))

(define (cheatsheet-open! model)
  (editor-set-text! (editor model) "")
  (reset-scroll! model)
  (set-selected! model (and (pair? (bindings model)) (field (car (bindings model)) "id")))
  (set-closed! model #f)
  (set-view! model (+ 1 (view model))))

(define (move-selection! model delta)
  (let* ((items (visible-bindings model))
         (index (list-index (lambda (item) (equal? (field item "id") (cheatsheet-selected model))) items)))
    (when (pair? items)
      (select! model (list-ref items (modulo (+ (or index 0) delta) (length items)))
               #:reveal? #t))))

(define (update-query! model)
  (let* ((items (visible-bindings model))
         (current (find (lambda (item) (equal? (field item "id") (cheatsheet-selected model))) items)))
    (unless current (set-selected! model (and (pair? items) (field (car items) "id"))))
    (reset-scroll! model)
    (ensure-selection-visible! model)
    (set-view! model (+ 1 (view model)))))

(define (cheatsheet-input! model message)
  (let ((event (field message "event")) (name (field message "name")))
    (cond
      ((equal? event "text")
       (let ((text (field message "text")))
         (and (string? text)
              (editor-input! (editor model) text max-query-length)
              (begin (update-query! model) #t))))
      ((member event '("scroll" "press" "release"))
       (cheatsheet-pointer! model message))
      ((equal? event "keypress")
       (cond ((equal? name "Escape") (set-closed! model #t) #t)
             ((equal? name "Down") (move-selection! model 1) #t)
             ((equal? name "Up") (move-selection! model -1) #t)
             ((equal? name "PageDown") (scroll-by! model 500) #t)
             ((equal? name "PageUp") (scroll-by! model -500) #t)
             ((editor-key! (editor model) message) (update-query! model) #t)
             ((and (equal? name "Return") (cheatsheet-selected model)) #t)
             (else #f)))
      (else #f))))

(define (cheatsheet-pointer! model message)
  (let ((event (field message "event")) (key (field message "key")))
    (cond
      ((and (member event '("press" "activate")) (string? key))
       (let ((binding (find (lambda (item) (equal? key (field item "id")))
                            (visible-bindings model))))
         (and binding (begin (select! model binding) #t))))
      ;; Rust scrolls the list itself and forwards a wheel only when the list is already at
      ;; an end; moving the estimate then would send an offset that jumps the list back.
      (else #f))))

(define (scroll-by! model delta)
  (let ((old (cheatsheet-scroll model)))
    (set-scroll! model (+ old delta))
    (clamp-scroll! model)
    (unless (= old (cheatsheet-scroll model)) (set-view! model (+ 1 (view model))))
    (not (= old (cheatsheet-scroll model)))))

(define (display-key key)
  (string-join
    (map (lambda (part)
           (cond ((equal? part "SUPER") "Super")
                 ((equal? part "SHIFT") "Shift")
                 ((equal? part "CTRL") "Ctrl")
                 ((equal? part "ALT") "Alt")
                 (else part)))
         (string-tokenize key))
    " "))

(define absolute-fill
  '((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0)))

(define (extend-root nodes . extra)
  (cons (append (car nodes) extra) (cdr nodes)))

(define (focus-ink nodes)
  (extend-root nodes `(states . ((focus . ((color . ,(theme-color 'background))))))))

(define (binding-row binding selected?)
  (let ((key (field binding "id")) (small (assq-ref font-size 'small)))
    (extend-root
      (layout-row key '((height . 34) (shrink . 0) (align . "center") (gap . 8)
                        (padding . #(0 6 0 6)))
        (layout-fill (string-append key "-bg")
                     (theme-color (if selected? 'primary-soft 'surface-raised))
                     #:states `((focus . ((color . ,(theme-color 'accent))))))
        (layout-row (string-append key "-keycap")
                    '((min_width . 56) (max_width . 126) (shrink . 0) (justify . "center")
                      (padding . #(4 8 4 8)))
          (layout-fill (string-append key "-keycap-bg") (theme-color 'surface))
          (focus-ink (layout-text (string-append key "-key") (display-key (field binding "key"))
                                  #:size small #:overflow "clip")))
        (focus-ink (layout-text (string-append key "-desc") (field binding "desc")
                                #:style '((grow . 1) (min_width . 0)))))
      '(input . #t) '(input_role . "button") '(transitions . ((offset . 80)))
      `(states . ((hover . ((offset . #(0 -1)))) (pressed . ((offset . #(0 1)))))))))

(define (group-nodes layout selected)
  (let ((id (string-append "cheatsheet-" (field layout "id"))))
    (apply layout-column id `((shrink . 0) (padding . #(0 0 ,group-gap 0)))
           (layout-text (string-append id "-title") (field layout "name")
                        #:size (assq-ref font-size 'larger) #:color (theme-color 'primary)
                        #:style `((height . ,group-height) (shrink . 0)))
           (map (lambda (binding)
                  (binding-row binding (equal? selected (field binding "id"))))
                (field layout "items")))))

(define (body-nodes model layouts)
  (let ((muted (theme-color 'text-muted)) (selected (cheatsheet-selected model)))
    (with-scroll
      (layout-scroll "cheatsheet-body" '((grow . 1) (shrink . 1) (min_height . 0))
        (if (null? layouts)
            (layout-text "cheatsheet-empty"
                         (if (null? (bindings model))
                             "No described keybinds"
                             "No keybinds match this filter")
                         #:size (assq-ref font-size 'large) #:color muted
                         #:style '((padding . #(12 0 0 0))))
            (apply layout-row "cheatsheet-columns" `((gap . ,column-gap))
                   (map (lambda (column)
                          (apply layout-column (format #f "cheatsheet-column-~a" column)
                                 '((grow . 1) (basis . 0) (min_width . 0))
                                 (map (lambda (layout) (group-nodes layout selected))
                                      (filter (lambda (layout) (= column (field layout "column")))
                                              layouts))))
                        (iota 3)))))
      "offset" (scroll-seq model) #:pixels (cheatsheet-scroll model))))

(define (search-nodes model)
  (let* ((query (cheatsheet-query model)) (empty? (string-null? query))
         (selection (editor-selection (editor model))))
    (layout-row "cheatsheet-search-box"
                `((height . ,search-height) (shrink . 0) (align . "center")
                  (padding . #(0 12 0 12)))
      (extend-root (layout-fill "cheatsheet-search" (theme-color 'surface-raised) #:input? #t)
                   '(autofocus . #t)
                   `(clipboard_text . ,(if selection
                                           (substring query (car selection) (cdr selection))
                                           "")))
      (layout-text "cheatsheet-query" (if empty? "Type to filter key or description…" query)
                   #:size (assq-ref font-size 'larger)
                   #:color (theme-color (if empty? 'text-muted 'text))))))

(define (cheatsheet-nodes model)
  (call-with-values (lambda () (group-layout model))
    (lambda (layouts _content-height)
      (let* ((vw (width model)) (vh (height model))
             (pw (panel-width model)) (ph (panel-height model))
             (muted (theme-color 'text-muted))
             (matches (length (visible-bindings model)))
             (fixed (lambda (height) `((height . ,height) (shrink . 0)))))
        (list->vector
          (cons
            `((key . "cheatsheet-scrim") (kind . "rect") (bounds . ,(vector 0 0 vw vh))
              (color . ,(theme-color 'scrim)))
            (layout-column "cheatsheet-panel"
                           `((width . ,pw) (height . ,ph) (gap . ,panel-gap)
                             (padding . #(,panel-padding-top 24 ,panel-padding-bottom 24))
                             (anchor . ((point . ,(vector (/ vw 2) (/ vh 2)))
                                        (align . #(0.5 0.5))
                                        (within . ,(vector 0 0 vw vh)))))
              (layout-fill "cheatsheet-panel-bg" (theme-color 'surface))
              (map (lambda (node)
                     (acons 'layout `((position . "absolute") (left . 0) (top . 0)
                                      (width . ,pw) (height . ,ph))
                            node))
                   (woodland-frame-nodes "cheatsheet-frame" 0 0 pw ph))
              (list `((key . "cheatsheet-cap") (kind . "rect") (color . ,(theme-color 'primary))
                      (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0)
                                 (height . 5)))))
              (layout-text "cheatsheet-title" "Keybinds" #:size (assq-ref font-size 'extra-large)
                           #:style (fixed title-height))
              (search-nodes model)
              (layout-text "cheatsheet-status"
                           (if (string-null? (cheatsheet-query model))
                               (cheatsheet-status model)
                               (format #f "~a matches · ~a" matches (cheatsheet-status model)))
                           #:color muted #:style (fixed status-height))
              (body-nodes model layouts)
              (layout-text "cheatsheet-footer"
                           "↑ ↓ select · type to filter · wheel scroll · Esc close"
                           #:size (assq-ref font-size 'small) #:color muted
                           #:style (fixed footer-height)))))))))
