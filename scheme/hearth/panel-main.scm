;;; guile -L scheme scheme/hearth/panel-main.scm SOCKET NAME [--bin DIR] [--config DIR]
;;;       [--anchor OUTPUT EDGE X Y W H [--hover]]
;;;       [--channel NAME] [--hosted] [--size WxH]
;;; Entry point `hearth panel` starts for a config root's panels.
(use-modules (hearth panel-host) (ice-9 match))

(define (options args)
  (let loop ((args args) (out '()))
    (match args
      (() out)
      (("--bin" dir . rest) (loop rest (acons 'bin dir out)))
      (("--config" dir . rest) (loop rest (acons 'config dir out)))
      (("--anchor" o e x y w h . rest) (loop rest (acons 'anchor (list o e x y w h) out)))
      (("--hover" . rest) (loop rest (acons 'hover #t out)))
      (("--channel" name . rest) (loop rest (acons 'channel name out)))
      (("--hosted" . rest) (loop rest (acons 'hosted #t out)))
      (("--size" size . rest)
       (loop rest (acons 'size (match (map string->number (string-split size #\x))
                                 (((? exact-integer? w) (? exact-integer? h)) (cons w h)))
                         out)))
      (_ (error "Unknown panel-main argument" args)))))

(match (cdr (command-line))
  ((socket name . rest)
   (let* ((options (options rest))
          (option (lambda (key) (assq-ref options key))))
     (run-panel name #:socket socket #:config-dir (option 'config) #:bin-dir (option 'bin)
                #:anchor (option 'anchor) #:hover? (option 'hover) #:hosted? (option 'hosted)
                #:channel (or (option 'channel) "desktop") #:size (option 'size))
     (exit 0)))
  (_ (format (current-error-port) "Usage: panel-main.scm SOCKET NAME [--bin DIR] [--config DIR] [--anchor O E X Y W H [--hover]] [--channel NAME] [--hosted] [--size WxH]\n")
     (exit 2)))
