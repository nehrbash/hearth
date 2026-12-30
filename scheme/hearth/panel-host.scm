(define-module (hearth panel-host)
  #:use-module (hearth ui)
  #:use-module (hearth controls)
  #:use-module (hearth links)
  #:use-module (hearth theme)
  #:use-module (hearth panel)
  #:use-module (hearth config)
  #:use-module (worker-io)
  #:use-module (json)
  #:use-module (ice-9 match)
  #:use-module (ice-9 popen)
  #:use-module (ice-9 threads)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (run-panel parse-anchor anchor? anchor-edge anchor->placement fit-panel-nodes
            panel-reveal
            workers-from-config worker-with-config manifest-placement
            start-worker close-worker! read-worker! worker-send! worker? worker-alive?
            worker-name worker-input worker-pid worker-kind worker-failure-reported?
            set-worker-failure-reported! run-one-shot make-backend-send))

(define (field value key)
  (and (list? value) (or (assoc-ref value key) (assq-ref value (string->symbol key)))))
(define (require value message) (unless value (error message)))
(define (now-ms) (quotient (* 1000 (get-internal-real-time)) internal-time-units-per-second))
(define (worker-ref worker name) (field worker name))
(define (node-set node key value)
  (let ((name (string->symbol key)))
    (acons name value (filter (lambda (entry) (not (eq? (car entry) name))) node))))

(define (open-worker worker)
  (let ((socket-path (worker-ref worker "socket")))
    (if socket-path
        (let ((port (socket AF_UNIX SOCK_STREAM 0)))
          (connect port AF_UNIX socket-path)
          (fcntl port F_SETFL (logior O_NONBLOCK (fcntl port F_GETFL)))
          (values port port #f (pipe-reader port) 'socket))
        (let* ((program (worker-ref worker "program"))
               (arguments (let ((value (worker-ref worker "arguments")))
                            (if (vector? value) (vector->list value) (or value '())))))
          (call-with-values (lambda () (apply (@@ (ice-9 popen) open-process) OPEN_BOTH program arguments))
            (lambda (input output pid)
              ;; An unbuffered port reads one byte per call, which makes a
              ;; thumbnail-sized line take minutes; select counts buffered input.
              (setvbuf input 'block 65536)
              (setvbuf output 'none)
              (for-each (lambda (port)
                          (fcntl port F_SETFL (logior O_NONBLOCK (fcntl port F_GETFL))))
                        (list input output))
              (values input output pid (pipe-reader input) 'process)))))))

(define-record-type <worker>
  (make-worker name input output pid reader kind shutdown-grace alive reaped failure-reported outgoing lock condition writer)
  worker?
  (name worker-name) (input worker-input) (output worker-output)
  (pid worker-pid) (reader worker-reader) (kind worker-kind)
  (shutdown-grace worker-shutdown-grace)
  (alive worker-alive? set-worker-alive!) (reaped worker-reaped? set-worker-reaped!)
  (failure-reported worker-failure-reported? set-worker-failure-reported!)
  (outgoing worker-outgoing set-worker-outgoing!) (lock worker-lock)
  (condition worker-condition) (writer worker-writer set-worker-writer!))

(define (worker-write-loop worker)
  (let loop ()
    (let ((request (with-mutex (worker-lock worker)
                     (let wait ()
                       (cond ((pair? (worker-outgoing worker))
                              (let ((request (car (worker-outgoing worker))))
                                (set-worker-outgoing! worker (cdr (worker-outgoing worker))) request))
                             ((worker-alive? worker)
                              (wait-condition-variable (worker-condition worker) (worker-lock worker))
                              (wait))
                             (else #f))))))
      (when request
        (catch #t
          (lambda () (pipe-write! (worker-output worker) request))
          (lambda _
            (with-mutex (worker-lock worker)
              (set-worker-alive! worker #f)
              (set-worker-outgoing! worker '())
              (broadcast-condition-variable (worker-condition worker)))))
        (loop)))))

(define (worker-send! worker request)
  (with-mutex (worker-lock worker)
    (require (worker-alive? worker) (format #f "Worker ~a is unavailable" (worker-name worker)))
    (require (< (length (worker-outgoing worker)) 16) "Worker request queue is full")
    (set-worker-outgoing! worker (append (worker-outgoing worker) (list request)))
    (signal-condition-variable (worker-condition worker)))
  #t)

(define (start-worker spec)
  (call-with-values (lambda () (open-worker spec))
    (lambda (input output pid reader kind)
      (let ((worker (make-worker (worker-ref spec "name") input output pid reader kind
                                 (or (worker-ref spec "shutdown_grace_ms") 1000) #t #f #f
                                 '() (make-mutex) (make-condition-variable) #f)))
        (set-worker-writer! worker (call-with-new-thread (lambda () (worker-write-loop worker))))
        worker))))

(define (close-worker! worker)
  (unless (worker-reaped? worker)
    (with-mutex (worker-lock worker)
      (set-worker-alive! worker #f)
      (set-worker-outgoing! worker '())
      (broadcast-condition-variable (worker-condition worker)))
    (catch #t (lambda () (close-port (worker-output worker))) (lambda _ #f))
    (unless (eq? (worker-input worker) (worker-output worker))
      (catch #t (lambda () (close-port (worker-input worker))) (lambda _ #f)))
    (when (worker-pid worker)
      (catch 'system-error (lambda () (kill (worker-pid worker) SIGTERM)) (lambda _ #f))
      (let wait ((remaining (quotient (worker-shutdown-grace worker) 10)))
        (when (zero? (car (waitpid (worker-pid worker) WNOHANG)))
          (if (zero? remaining)
              (begin (kill (worker-pid worker) SIGKILL) (waitpid (worker-pid worker)))
              (begin (usleep 10000) (wait (- remaining 1)))))))
    (set-worker-reaped! worker #t)))

(define (read-worker! worker)
  (if (worker-alive? worker)
    (let drain ()
      (let ((message ((worker-reader worker))))
        (if message (cons message (drain)) '())))
    '()))

(define (close-process! input output pid)
  (for-each (lambda (port)
              (catch #t (lambda () (unless (port-closed? port) (close-port port))) (lambda _ #f)))
            (list input output))
  (catch 'system-error
    (lambda ()
      (when (zero? (car (waitpid pid WNOHANG))) (kill pid SIGKILL) (waitpid pid)))
    (lambda _ #f)))

(define (run-one-shot spec request workers)
  (catch #t
    (lambda ()
      (let* ((arguments (worker-ref spec "arguments"))
             (process (call-with-values
                        (lambda () (apply (@@ (ice-9 popen) open-process) OPEN_BOTH
                                          (worker-ref spec "program") (vector->list arguments))) list))
             (input (car process)) (output (cadr process)) (pid (caddr process)))
        (dynamic-wind
          (lambda () #t)
          (lambda ()
            (with-mutex (assoc-ref workers 'result-lock)
              (require (not (vector-ref (assoc-ref workers 'closing) 0)) "Panel closed")
              (let ((jobs (assoc-ref workers 'jobs)))
                (vector-set! jobs 0 (cons pid (vector-ref jobs 0)))))
            (setvbuf output 'none)
            (pipe-write! output
              (filter (lambda (entry) (not (member (car entry) '(request_id type "request_id" "type")))) request))
            (close-port output)
            (let* ((reader (pipe-reader input)) (deadline (+ (now-ms) 5000))
                   (reply (let read ()
                            (or (reader)
                                (begin
                                  (require (< (now-ms) deadline) "Service action timed out")
                                  (select (list input) '() '() 0 20000)
                                  (read)))))
                   (status (let wait ()
                             (let ((result (waitpid pid WNOHANG)))
                               (if (positive? (car result)) (cdr result)
                                   (begin
                                     (require (< (now-ms) deadline) "Service action timed out")
                                     (usleep 10000) (wait)))))))
              `((type . "result") (request_id . ,(field request "request_id"))
                (status . ,(if (and (equal? 0 (status:exit-val status))
                                    (equal? (field reply "status") "executed")) "applied" "unknown")))))
          (lambda ()
            (close-process! input output pid)
            (with-mutex (assoc-ref workers 'result-lock)
              (let ((jobs (assoc-ref workers 'jobs)))
                (vector-set! jobs 0 (delete pid (vector-ref jobs 0)))))))))
    (lambda (key . args)
      (format (current-error-port) "desktop action failed: ~a ~s\n" key args)
      `((type . "result") (request_id . ,(field request "request_id")) (status . "unknown")))))

;; CURRENT-WORKERS is a thunk because the worker table is built after the sender.
(define (make-backend-send current-workers spec-by-name)
  (lambda (name request)
    (let* ((workers (current-workers))
           (worker (assoc-ref workers name)) (spec (assoc-ref spec-by-name name)))
      (require spec (format #f "Worker ~a is unavailable" name))
      (if (worker-ref spec "oneshot")
          (begin
            (with-mutex (assoc-ref workers 'result-lock)
              (require (not (vector-ref (assoc-ref workers 'closing) 0)) "Panel closed")
              (require (not (vector-ref (assoc-ref workers 'busy) 0)) "Service action pending")
              (vector-set! (assoc-ref workers 'busy) 0 #t))
            (call-with-new-thread
              (lambda ()
                (let ((reply (run-one-shot spec request workers)))
                  (with-mutex (assoc-ref workers 'result-lock)
                    (vector-set! (assoc-ref workers 'busy) 0 #f)
                    (unless (vector-ref (assoc-ref workers 'closing) 0)
                      (let ((queue (assoc-ref workers 'results)))
                        (vector-set! queue 0 (append (vector-ref queue 0) (list (list name reply)))))))))))
          (begin
            (require (and worker (worker-alive? worker)) (format #f "Worker ~a is unavailable" name))
            (worker-send! worker request))))))


;;; Anchor and placement

(define-record-type <anchor>
  (make-anchor output edge x y width height)
  anchor?
  (output anchor-output) (edge anchor-edge)
  (x anchor-x) (y anchor-y) (width anchor-width) (height anchor-height))

(define (valid-output-name? text)
  (and (positive? (string-length text))
       (string-every (lambda (c) (or (char-alphabetic? c) (char-numeric? c) (memv c '(#\- #\_ #\.)))) text)))

;; FIELDS is OUTPUT EDGE X Y W H as strings: the bar's edge and the activating
;; control's rectangle in output logical pixels. Anything malformed is #f.
(define (parse-anchor fields)
  (match fields
    (((? string? output) (? string? edge) x y w h)
     (let ((edge (assoc-ref '(("left" . left) ("right" . right) ("top" . top) ("bottom" . bottom)) edge))
           (numbers (map (lambda (text) (and (string? text) (string->number text))) (list x y w h))))
       (and edge (valid-output-name? output)
            (every (lambda (n) (and n (real? n) (not (nan? n)) (not (inf? n)))) numbers)
            (>= (caddr numbers) 0) (>= (cadddr numbers) 0)
            (apply make-anchor output edge numbers))))
    (_ #f)))

;; The popout opens on the side away from the bar edge. ALIGN 'top hangs it
;; from whichever end of the control is nearer the output's centre, so a short
;; panel stays beside it; 'center centres NOMINAL, the panel's (WIDTH . HEIGHT),
;; on the control along the bar. The renderer clamps the result inside WITHIN.
;; A centred popout is centred on its nominal size and keeps that top edge, so
;; controls do not move under the pointer when its height changes. GAP is kept to the
;; output's edges, OFFSET to the bar.
(define* (anchor->placement anchor width height #:optional (gap 8) (align 'top) (nominal #f)
                            (offset gap))
  (let* ((x (anchor-x anchor)) (y (anchor-y anchor))
         (w (anchor-width anchor)) (h (anchor-height anchor))
         (lower? (> (+ y (/ h 2)) (/ height 2)))
         (right? (> (+ x (/ w 2)) (/ width 2)))
         (center? (eq? align 'center))
         (along-y (if center?
                      (- (+ y (/ h 2)) (/ (if nominal (cdr nominal) (- height (* 2 gap))) 2))
                      (if lower? (+ y h) y)))
         (along-x (if center?
                      (- (+ x (/ w 2)) (/ (if nominal (car nominal) (- width (* 2 gap))) 2))
                      (if right? (+ x w) x)))
         (flip-y (if (and lower? (not center?)) 1 0))
         (flip-x (if (and right? (not center?)) 1 0))
         (point+align
           (case (anchor-edge anchor)
             ((right) (list (vector (- x offset) along-y) (vector 1 flip-y)))
             ((left) (list (vector (+ x w offset) along-y) (vector 0 flip-y)))
             ((top) (list (vector along-x (+ y h offset)) (vector flip-x 0)))
             (else (list (vector along-x (- y offset)) (vector flip-x 1))))))
    `((point . ,(car point+align)) (align . ,(cadr point+align))
      (within . ,(vector gap gap (max 0 (- width (* 2 gap))) (max 0 (- height (* 2 gap))))))))

(define (centered-placement width height gap)
  `((point . ,(vector (/ width 2) (/ height 2))) (align . #(0.5 0.5))
    (within . ,(vector gap gap (max 0 (- width (* 2 gap))) (max 0 (- height (* 2 gap)))))))

;;; Scene fitting

(define (backdrop width height anchor hover?)
  (cond
    ;; Whatever opened a hover popout closes it, and the desktop stays usable beside it.
    (hover? '())
    ;; Transparent and clickable, so a click beside the popout dismisses it.
    (anchor
     `(((key . "panel-dismiss") (kind . "rect") (input . #t)
        (bounds . ,(vector 0 0 width height)) (color . #(0 0 0 0)))))
    (else
     `(((key . "panel-scrim") (kind . "rect")
        (bounds . ,(vector 0 0 width height)) (color . ,(theme-color 'scrim)))))))

(define (layout-root nodes)
  (find (lambda (node)
          (and (field node "layout")
               (let ((parent (field node "parent"))) (or (not parent) (eq? parent 'null)))))
        (vector->list nodes)))

;; How a host stage brings the panel in: out of the bar's edge, sharing the blob MERGE
;; names, or by fading without an anchor.
(define (panel-reveal anchor merge)
  (if (not anchor)
      '((key . "panel-body"))
      `((key . "panel-body") (edge . ,(symbol->string (anchor-edge anchor)))
        (at . ,(case (anchor-edge anchor)
                 ((left) (+ (anchor-x anchor) (anchor-width anchor)))
                 ((top) (+ (anchor-y anchor) (anchor-height anchor)))
                 ((right) (anchor-x anchor))
                 (else (anchor-y anchor))))
        ,@(if merge `((blob . ,(car merge)) (radius . ,(cdr merge))) '()))))

;; A laid-out panel keeps its own size; the renderer places it from the anchor.
;; The frame hook supplies nodes drawn behind the panel's content; a MERGED? panel
;; touches the bar and has its background drawn by the host.
(define* (fit-panel-nodes nodes width height #:optional anchor (align 'top) (nominal #f) (hover? #f)
                          (merged? #f))
  (let ((root (layout-root nodes)))
    (if (not root)
        (list->vector (append (backdrop width height anchor hover?) (vector->list nodes)))
        (let* ((gap (if anchor 8 12))
               (placement (if anchor
                              (anchor->placement anchor width height gap align nominal
                                                 (if merged? 0 gap))
                              (centered-placement width height gap)))
               (key (field root "key"))
               (style (node-set (node-set (field root "layout") "anchor" placement)
                                "max_height" (max 0 (- height (* 2 gap)))))
               ;; What fills the panel moves and grows as its root does.
               (motion (let ((value (field root "transitions")))
                         (if value `((transitions . ,value)) '())))
               (frame (map (lambda (node)
                             (append (if (field node "transitions") '() motion)
                                     (if (field node "parent") node (acons 'parent key node))))
                           ((if merged? theme-merge-frame theme-frame) key width height))))
          (list->vector
            (append
              (backdrop width height anchor hover?)
              (map (lambda (node)
                     (if (eq? node root) (node-set (node-set node "layout" style) "order" 1) node))
                   (vector->list nodes))
              (list `((key . "panel-body") (parent . ,key) (kind . "rect") (order . -101)
                      ,@(if anchor '((input . #t)) '())
                      (color . #(0 0 0 0))
                      (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0)
                                 (bottom . 0)))
                      ,@motion))
              frame))))))

;;; Worker specs from DIR/workers.json

(define (resolve-program dir program)
  (if (string-prefix? "/" program) program (string-append dir "/" program)))

(define (read-json-file file)
  (and file (file-exists? file) (call-with-input-file file json->scm)))

;; The private workers of DIR/workers.json, the format of docs/hub.md:
;; {"version": 1, "workers": {NAME: {"argv": [PROGRAM, ARG...], "oneshot": BOOL}}}.
;; An entry with a "class" is a hub service and is not private. PROGRAM is
;; absolute or relative to DIR, and nothing runs through a shell.
(define (private-worker-entry document name)
  (unless (and (list? document) (eqv? 1 (field document "version")))
    (error "workers.json: version must be 1"))
  (let* ((workers (field document "workers"))
         (entry (and (list? workers) (assoc-ref workers name)))
         (argv (and entry (field entry "argv"))))
    (unless (and (vector? argv) (positive? (vector-length argv))
                 (every string? (vector->list argv))
                 (not (member ".." (string-split (vector-ref argv 0) #\/))))
      (error "Worker is not declared in workers.json" name))
    (when (field entry "class")
      (error "Worker is a hub service, not private to panels" name))
    (for-each (lambda (key)
                (unless (member (if (symbol? (car key)) (symbol->string (car key)) (car key))
                                '("argv" "oneshot"))
                  (error "Unknown worker field" name (car key))))
              entry)
    (unless (boolean? (or (field entry "oneshot") #f))
      (error "oneshot must be a boolean" name))
    entry))

;; NAMES are the workers a panel declared.
(define (workers-from-config dir names)
  (if (null? names)
      '()
      (let ((document (and dir (read-json-file (string-append dir "/workers.json")))))
        (map (lambda (name)
               (let* ((entry (private-worker-entry document name))
                      (argv (field entry "argv")))
                 `((name . ,name)
                   (program . ,(resolve-program dir (vector-ref argv 0)))
                   (arguments . ,(list->vector (cdr (vector->list argv))))
                   ,@(if (eq? (field entry "oneshot") #t) '((oneshot . #t)) '()))))
             names))))

;; Hearth's own workers that read settings from the config root; the others
;; reject the flag.
(define config-aware-workers
  '("hearth-capture" "hearth-desktop" "hearth-guix" "hearth-wallpaper"))

(define (spec-set spec key value)
  (cons (cons (string->symbol key) value)
        (filter (lambda (entry)
                  (not (member (car entry) (list key (string->symbol key)))))
                spec)))

;; Hands the canonical config root to a Hearth worker so it never resolves
;; `active` on its own.
(define (worker-with-config spec bin-dir config-dir)
  (let* ((program (worker-ref spec "program"))
         (arguments (worker-ref spec "arguments"))
         (arguments (cond ((vector? arguments) (vector->list arguments))
                          ((list? arguments) arguments)
                          (else '()))))
    ;; hearth-guix and hearth-wallpaper strip one --config, so a second one
    ;; would reach their subcommand parser.
    (if (and bin-dir config-dir (string? program)
             (equal? (dirname program) (string-trim-right bin-dir #\/))
             (member (basename program) config-aware-workers)
             (not (member "--config" arguments)))
        (spec-set spec "arguments" (list->vector (cons* "--config" config-dir arguments)))
        spec)))

;;; Popout alignment from DIR/panels.json

;; The panel's align ('top or 'center) and nominal size (WIDTH . HEIGHT) from
;; its manifest entry; a missing manifest or entry gives the generic default.
(define (manifest-placement dir name)
  (let* ((document (and dir (read-json-file (string-append dir "/panels.json"))))
         (entry (and (list? document) (assoc-ref document name)))
         (align (and entry (field entry "align"))))
    (unless (member align '(#f "top" "center"))
      (error "Invalid panels.json align" name align))
    (values (if (equal? align "center") 'center 'top)
            (and entry (field entry "max_width") (field entry "max_height")
                 (cons (field entry "max_width") (field entry "max_height"))))))

;;; The run loop

(define (start-service-workers specs notify!)
  (let ((workers (list (cons 'results (vector '())) (cons 'jobs (vector '()))
                       (cons 'closing (vector #f)) (cons 'busy (vector #f))
                       (cons 'result-lock (make-mutex)))))
    (for-each
      (lambda (spec)
        (unless (worker-ref spec "oneshot")
          (let ((name (worker-ref spec "name")))
            (catch #t
              (lambda () (set! workers (acons name (start-worker spec) workers)))
              (lambda (key . args)
                (format (current-error-port) "panel worker ~a unavailable: ~a ~s\n" name key args)
                (notify! name '((type . "unavailable") (status . "unavailable")
                                (error . "Service unavailable"))))))))
      specs)
    workers))

;; Reported once and naming only a key, so one from an older scene still counts.
(define lasting-events '("hover_enter" "hover_leave" "scroll" "leave"))
(define gestures '("press" "activate" "context"))
;; These continue a press that was accepted, and usually cause the redraw they outrun.
(define continuations '("drag" "release" "cancel"))
(define host-wait-ms 5000)
(define release-wait-ms 400)

;; Hooks know their panel's channel as "desktop" wherever it is drawn.
(define (local-message message)
  (acons "channel" "desktop" (alist-delete "channel" message)))

(define (run-loop name panel model socket channel config-dir bin-dir anchor hover? hosted? stopped? size)
  (define (hook symbol . default) (apply panel-hook panel symbol default))
  (define-values (align nominal) (manifest-placement config-dir name))
  (let* ((noop (lambda args #f))
         (declared (map (lambda (spec) (worker-with-config spec bin-dir config-dir))
                        (or (let ((specs (hook 'panel-worker-specs #f))) (and specs (specs model)))
                            (workers-from-config config-dir (panel-workers-declared panel)))))
         (workers #f) (connection #f) (connected? #f)
         (width (if size (car size) 720)) (height (if size (cdr size) 760))
         (started (now-ms)) (dirty? #t) (button-keys '()) (dismissed? #f))
    (define (safe-callback thunk)
      (catch #t thunk
        (lambda (key . arguments)
          (format (current-error-port) "panel ~a callback failed: ~a ~s\n" name key arguments)
          #f)))
    (define (message! worker-name message send!)
      ((hook 'panel-message! noop) model worker-name message send!))
    (define (nodes) ((hook 'panel-nodes) model))
    (define (data)
      (let* ((data ((hook 'panel-data (lambda (model) '())) model))
             (data (acons 'late_gestures #t data))
             (data (if hover? (acons 'input_region "nodes" data) data)))
        (if (and hosted? (not (assq 'reveal data)))
            (acons 'reveal (panel-reveal (and (not overlay?) anchor) merge) data)
            data)))
    (define overlay? (equal? (panel-manifest-surface name) "overlay"))
    (define merge (and hosted? anchor (not overlay?) (theme-merge)))
    (define (rendered-nodes)
      (if overlay? (nodes)
          (fit-panel-nodes (nodes) width height anchor align nominal hover? (and merge #t))))
    (define (remember-buttons! scene)
      (set! button-keys
        (filter-map (lambda (node)
                      (and (eq? (field node "input") #t)
                           (equal? (field node "input_role") "button")
                           (field node "key"))) (vector->list scene))))
    (define send!
      (make-backend-send (lambda () workers)
        (map (lambda (spec) (cons (worker-ref spec "name") spec)) declared)))
    (define (worker-unavailable! worker-name worker)
      (unless (worker-failure-reported? worker)
        (set-worker-failure-reported! worker #t)
        (close-worker! worker)
        (safe-callback
          (lambda ()
            (message! worker-name
                      `((type . "unavailable") (status . "unavailable")
                        (error . ,(format #f "~a worker stopped" worker-name))) send!)))
        (set! dirty? #t)))
    ;; Returns once a frame without the keyboard is on screen, or after a short wait.
    (define (release-keyboard!)
      (ui-sync! connection (ui-nodes connection)
                #:data (acons 'keyboard "none" (alist-delete 'keyboard (data))) #:pipeline? #t)
      (let ((sequence (ui-seq connection)) (deadline (+ (now-ms) release-wait-ms)))
        (let wait ()
          (let* ((left (- deadline (now-ms)))
                 (message (and (positive? left) (ui-receive connection #:timeout (/ left 1000.0)))))
            (when (and (positive? left)
                       (not (and message (equal? (field message "type") "presented")
                                 (equal? (field message "epoch") (ui-epoch connection))
                                 (>= (field message "seq") sequence))))
              (wait))))))
    (define (leave!)
      (let ((actions (panel-release-actions)))
        (when (pair? actions)
          (when (and connection connected?) (safe-callback release-keyboard!))
          (for-each safe-callback actions))))
    (panel-release-begin!)
    (set! workers (start-service-workers declared (lambda (n m) (message! n m send!))))
    (dynamic-wind
      (lambda () #t)
      (lambda ()
        (safe-callback (lambda () ((hook 'panel-start! noop) model send!)))
        (when size
          (safe-callback (lambda () ((hook 'panel-viewport! noop) model width height))))
        (let loop ()
          (when (stopped?) (throw 'quit 0))
          (for-each
            (lambda (entry)
              (let ((worker-name (car entry)) (worker (cdr entry)))
                (when (worker? worker)
                  (if (worker-alive? worker)
                      (let ((messages
                             (catch #t (lambda () (read-worker! worker))
                               (lambda (key . arguments)
                                 (format (current-error-port) "panel ~a worker ~a failed: ~a ~s\n"
                                         name worker-name key arguments)
                                 (worker-unavailable! worker-name worker)
                                 '()))))
                        (for-each (lambda (message)
                                    (when (safe-callback (lambda () (message! worker-name message send!)))
                                      (set! dirty? #t)))
                                  messages))
                      (worker-unavailable! worker-name worker)))))
            workers)
          (let ((queue (assoc-ref workers 'results)))
            (when (pair? (vector-ref queue 0))
              (let ((items (with-mutex (assoc-ref workers 'result-lock)
                             (let ((items (vector-ref queue 0))) (vector-set! queue 0 '()) items))))
                (for-each (lambda (item)
                            (when (safe-callback (lambda () (message! (car item) (cadr item) send!)))
                              (set! dirty? #t)))
                          items))))
          (when (safe-callback (lambda () ((hook 'panel-tick! noop) model (now-ms))))
            (set! dirty? #t))
          (when (safe-callback (lambda () (theme-poll! (now-ms)))) (set! dirty? #t))
          (when (or dismissed? (safe-callback (lambda () ((hook 'panel-closed? noop) model))))
            (leave!)
            (throw 'panel-closed 0))
          (catch #t
            (lambda ()
              (unless connection
                (let ((scene (rendered-nodes)))
                  (remember-buttons! scene)
                  (set! connection (make-ui-client socket channel scene (data)))
                  (ui-connect! connection) (set! connected? #t)
                  (safe-callback
                    (lambda () ((hook 'panel-capabilities! noop) model (ui-capabilities connection))))
                  (set! dirty? #t)))
              (let drain ()
                (let ((message (ui-receive connection #:timeout 0)))
                  (when message
                    (cond
                      ((equal? (field message "type") "viewport")
                       (let ((w (field message "width")) (h (field message "height")))
                         (when (and (number? w) (number? h) (> w 0) (> h 0))
                           (set! width w) (set! height h)
                           (safe-callback (lambda () ((hook 'panel-viewport! noop) model w h)))))
                       (set! dirty? #t))
                      ((and (equal? (field message "type") "input")
                            (equal? (field message "channel") channel)
                            (equal? (field message "epoch") (ui-epoch connection))
                            (let ((seq (field message "seq")))
                              (or (and (equal? seq (ui-applied-seq connection))
                                       (or (equal? seq (ui-seq connection))
                                           (member (field message "event") continuations)
                                           (and (member (field message "event") gestures)
                                                (ui-target-unchanged? connection
                                                                      (field message "key")))))
                                  (and (exact-integer? seq) (positive? seq) (<= seq (ui-seq connection))
                                       (or (member (field message "event") lasting-events)
                                           (safe-callback
                                             (lambda () ((hook 'panel-input-stale? noop) model message))))))))
                       (when (safe-callback
                              (lambda ()
                                (cond
                                  ((equal? (field message "event") "leave")
                                   (let ((depart! (hook 'panel-leave! #f)))
                                     (if depart! (depart! model) (set! dismissed? #t))))
                                  ((equal? (field message "key") "panel-body") #f)
                                  ((equal? (field message "key") "panel-dismiss")
                                   (when (equal? (field message "event") "activate")
                                     (set! dismissed? #t))
                                   #f)
                                  ((and (string? (field message "link"))
                                        (or (equal? (field message "event") "activate")
                                            (control-key-activate? message)))
                                   (open-link! (field message "link")))
                                  ((or (equal? (field message "event") "activate")
                                       (and (control-key-activate? message)
                                            (member (field message "key") button-keys)))
                                   ((hook 'panel-activate! noop) model (field message "key") send!))
                                  (else
                                   ((hook 'panel-input! noop) model (local-message message) "desktop"
                                    (ui-epoch connection) (ui-applied-seq connection)
                                    (ui-seq connection) send!)))))
                         (set! dirty? #t))))
                    (drain))))
              (when (and dirty? (= (ui-applied-seq connection) (ui-seq connection)))
                (let ((scene (rendered-nodes)))
                  (ui-sync! connection scene #:data (data))
                  (remember-buttons! scene)
                  (set! dirty? #f))))
            (lambda (key . arguments)
              (when (memq key '(quit interrupt panel-closed)) (apply throw key arguments))
              (when connected? (throw 'panel-closed 0))
              (when (and hosted? (> (- (now-ms) started) host-wait-ms))
                (error "The host stage did not answer" socket))
              (format (current-error-port) "panel renderer disconnected: ~a ~s\n" key arguments)
              (when connection (ui-close! connection)) (set! connection #f) (set! dirty? #t)))
          (select (append (filter-map (lambda (entry)
                                        (and (worker? (cdr entry)) (worker-alive? (cdr entry))
                                             (worker-input (cdr entry))))
                                      workers)
                          (if (and connection (ui-port connection)) (list (ui-port connection)) '()))
                  '() '() 0 20000)
          (loop)))
      (lambda ()
        (when connection (ui-close! connection))
        (let ((pids (with-mutex (assoc-ref workers 'result-lock)
                      (vector-set! (assoc-ref workers 'closing) 0 #t)
                      (let* ((jobs (assoc-ref workers 'jobs)) (pids (vector-ref jobs 0)))
                        (vector-set! jobs 0 '())
                        pids))))
          (for-each (lambda (pid)
                      (catch 'system-error (lambda () (kill pid SIGKILL)) (lambda _ #f))
                      (catch 'system-error (lambda () (waitpid pid)) (lambda _ #f)))
                    pids))
        (for-each (lambda (entry) (when (worker? (cdr entry)) (close-worker! (cdr entry)))) workers)))))

;; Runs the panel registered as NAME against the renderer at SOCKET until it
;; closes, is dismissed or is stopped. CONFIG-DIR supplies panels.json,
;; config.scm, panels.json and workers.json; without one the registry must
;; already be filled. ANCHOR is the list of --anchor fields, or #f for a
;; centred panel. BIN-DIR is where Hearth's worker binaries live; panel modules
;; that name a worker by role find it through HEARTH_BIN. HOVER? opens an anchored
;; popout that takes input only over its card. HOSTED? is for a renderer that draws other
;; scenes too and moves the panel in and out.
;; SIZE is the (WIDTH . HEIGHT) of a surface known before the renderer reports it.
(define* (run-panel name #:key socket config-dir bin-dir anchor (hover? #f) (channel "desktop")
                    (hosted? #f) (stopped? #f) (install-signals? #t) (size #f))
  (require (string? socket) "run-panel needs a renderer socket")
  (let* ((flag #f)
         (stopped? (or stopped? (lambda () flag)))
         (anchor (and anchor (or (and (anchor? anchor) anchor) (parse-anchor anchor)))))
    (when bin-dir (setenv "HEARTH_BIN" bin-dir))
    (when install-signals?
      (sigaction SIGPIPE SIG_IGN)
      (sigaction SIGTERM (lambda (_) (set! flag #t)))
      (sigaction SIGINT (lambda (_) (set! flag #t))))
    (catch #t
      (lambda ()
        (panel-manifest-load! config-dir)
        (config-load! config-dir)
        (let ((panel (panel-ref name)))
          (unless panel (error "Unknown panel" name))
          (let ((model ((panel-hook panel 'make-panel) (symbol->string* name))))
            (run-loop (symbol->string* name) panel model socket channel config-dir bin-dir anchor
                      (and anchor hover?) hosted? stopped? size))))
      (lambda (key . arguments)
        (if (memq key '(quit interrupt panel-closed))
            0
            (begin
              (format (current-error-port) "panel ~a failed: ~a ~s\n" name key arguments)
              (apply throw key arguments)))))))

(define (symbol->string* name) (if (symbol? name) (symbol->string name) name))
