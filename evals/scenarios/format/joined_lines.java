//- /DriverConnectionController.java
package com.example.repro;

import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestMapping; import org.springframework.web.bind.annotation.RestController;

@RestController @RequestMapping("/demo")
public class DriverConnectionController {

    @PostMapping("/driver/connect")
    public ResponseEntity<String> connect() {
        return ResponseEntity.ok("");
    }

    @PostMapping("/driver/connect2") public Map<String, Object> connect2() {return new HashMap<>(); }

    @PostMapping("/driver/connect2")
    public List<String> list() {
        return Collections.emptyList(); }
}
//- /DriverConnectionController.java formatted
package com.example.repro;

import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RestController;

@RestController
@RequestMapping("/demo")
public class DriverConnectionController {

    @PostMapping("/driver/connect")
    public ResponseEntity<String> connect() {
        return ResponseEntity.ok("");
    }

    @PostMapping("/driver/connect2")
    public Map<String, Object> connect2() {
        return new HashMap<>();
    }

    @PostMapping("/driver/connect2")
    public List<String> list() {
        return Collections.emptyList();
    }
}
