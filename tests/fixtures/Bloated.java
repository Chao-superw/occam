package com.example.orders;

import java.util.Collections;
import java.util.List;

public class Bloated {
    @PostMapping("/orders")
    public List<String> handleOrder(@RequestBody OrderDto dto) {
        return extractLineTags(dto);
    }

    @SuppressWarnings("unchecked")
    private List<String> extractLineTags(OrderDto dto) {
        try {
            if (dto != null && dto.getItems() != null) {
                return dto.getItems();
            }
            return Collections.emptyList();
        } catch (Exception e) {
            return Collections.emptyList();
        }
    }
}
